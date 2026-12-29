use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::join_all;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    BudgetSpec, Member, Message, RagoError, RunContext, RunEvent, RunInput, RunOutput,
    TeamModeSpec, TeamSpec, TokenUsage, ToolCapability,
};
use rago_security::BudgetTracker;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::autonomy::{DelegateToMemberTool, DelegationPolicy};
use crate::context::{
    ContextMode, DEFAULT_MAX_NESTING_DEPTH, build_child_input, derive_child_context,
};
use crate::tasks::{SharedTaskBoard, TaskItem};

/// Coordination strategy for a `Team`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamMode {
    /// Leader delegates subtasks to members and synthesizes their combined outputs.
    Coordinate,
    /// Router selects exactly one member to handle the entire request.
    Route,
    /// Sends the same request concurrently to all members (`join_all`) and aggregates results.
    Broadcast,
    /// Executes a dependency-ordered `TaskBoard` across members in parallel waves.
    Tasks,
}

impl From<TeamModeSpec> for TeamMode {
    fn from(spec: TeamModeSpec) -> Self {
        match spec {
            TeamModeSpec::Coordinate => Self::Coordinate,
            TeamModeSpec::Route => Self::Route,
            TeamModeSpec::Broadcast => Self::Broadcast,
            TeamModeSpec::Tasks => Self::Tasks,
        }
    }
}

/// Custom routing function choosing which member ID should handle an input in `TeamMode::Route`.
pub type RouteSelector = Arc<dyn Fn(&RunInput, &[Arc<dyn Member>]) -> String + Send + Sync>;

/// Handle to a background sub-agent spawned by `Team::spawn_background`.
pub struct BackgroundSubAgentHandle {
    pub member_id: String,
    pub cancel: CancellationToken,
    handle: JoinHandle<Result<RunOutput, RagoError>>,
}

impl BackgroundSubAgentHandle {
    pub fn abort(&self) {
        self.cancel.cancel();
    }

    pub async fn join(self) -> Result<RunOutput, RagoError> {
        self.handle
            .await
            .map_err(|e| RagoError::Internal(format!("background sub-agent task failed: {e}")))?
    }
}

/// Multi-Agent orchestration engine implementing `rago_core::Member` (supports Nested Teams).
#[derive(Clone)]
pub struct Team {
    id: String,
    name: String,
    mode: TeamMode,
    leader: Option<Arc<dyn Member>>,
    members: Vec<Arc<dyn Member>>,
    budget_spec: BudgetSpec,
    context_mode: ContextMode,
    allowed_capabilities: Option<BTreeSet<ToolCapability>>,
    max_nesting_depth: u32,
    router: Option<RouteSelector>,
    tasks: Vec<TaskItem>,
    shared_task_board: Option<SharedTaskBoard>,
    aggregated_caps: Vec<ToolCapability>,
}

impl Team {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        mode: TeamMode,
        members: Vec<Arc<dyn Member>>,
    ) -> Result<Self, RagoError> {
        if members.is_empty() {
            return Err(RagoError::InvalidSpec(
                "team must have at least one member".to_string(),
            ));
        }
        let mut caps: Vec<ToolCapability> = members
            .iter()
            .flat_map(|m| m.capabilities().iter().copied())
            .collect();
        caps.sort();
        caps.dedup();

        Ok(Self {
            id: id.into(),
            name: name.into(),
            mode,
            leader: None,
            members,
            budget_spec: BudgetSpec::default(),
            context_mode: ContextMode::Isolated,
            allowed_capabilities: None,
            max_nesting_depth: DEFAULT_MAX_NESTING_DEPTH,
            router: None,
            tasks: Vec::new(),
            shared_task_board: None,
            aggregated_caps: caps,
        })
    }

    /// Attaches a live `SharedTaskBoard` so worker/planner agents equipped with
    /// `AddTaskTool` / `ReopenTaskTool` can dynamically modify the DAG mid-flight.
    pub fn with_shared_task_board(mut self, board: SharedTaskBoard) -> Self {
        self.shared_task_board = Some(board);
        self
    }

    /// Creates a `DelegateToMemberTool` bound to this team's members, capabilities,
    /// nesting depth limit, and a shared `BudgetTracker` for LLM-driven dynamic delegation.
    pub fn delegation_tool(
        &self,
        budget: Arc<BudgetTracker>,
    ) -> Result<DelegateToMemberTool, RagoError> {
        Ok(
            DelegateToMemberTool::new(self.members.clone(), budget)?.with_policy(
                DelegationPolicy {
                    allowed_capabilities: self.allowed_capabilities.clone(),
                    max_nesting_depth: self.max_nesting_depth,
                    context_mode: self.context_mode,
                },
            ),
        )
    }

    pub fn with_leader(mut self, leader: Arc<dyn Member>) -> Self {
        self.leader = Some(leader);
        self
    }

    pub fn with_budget(mut self, budget: BudgetSpec) -> Self {
        self.budget_spec = budget;
        self
    }

    pub fn with_context_mode(mut self, mode: ContextMode) -> Self {
        self.context_mode = mode;
        self
    }

    /// Restricts all child executions in this team to at most `caps` (`parent ∩ team ∩ member`).
    pub fn with_allowed_capabilities(
        mut self,
        caps: impl IntoIterator<Item = ToolCapability>,
    ) -> Self {
        let set: BTreeSet<ToolCapability> = caps.into_iter().collect();
        self.aggregated_caps = self
            .aggregated_caps
            .iter()
            .copied()
            .filter(|c| set.contains(c))
            .collect();
        self.allowed_capabilities = Some(set);
        self
    }

    pub fn with_max_nesting_depth(mut self, depth: u32) -> Self {
        self.max_nesting_depth = depth.max(1);
        self
    }

    pub fn with_router(mut self, router: RouteSelector) -> Self {
        self.router = Some(router);
        self
    }

    pub fn with_tasks(mut self, tasks: Vec<TaskItem>) -> Self {
        self.tasks = tasks;
        self
    }

    pub fn mode(&self) -> TeamMode {
        self.mode
    }

    pub fn member(&self, member_id: &str) -> Option<Arc<dyn Member>> {
        self.members.iter().find(|m| m.id() == member_id).cloned()
    }

    /// Transfers active execution ownership directly to a target member under least-privilege bounds.
    pub async fn handoff(
        &self,
        to_member_id: &str,
        parent_ctx: &RunContext,
        input: RunInput,
    ) -> Result<RunOutput, RagoError> {
        let target = self.member(to_member_id).ok_or_else(|| {
            RagoError::InvalidSpec(format!("handoff target member '{to_member_id}' not found"))
        })?;
        let budget = BudgetTracker::from_spec(&self.budget_spec);
        let child_ctx = derive_child_context(
            parent_ctx,
            self.allowed_capabilities.as_ref(),
            target.capabilities(),
            &budget,
            self.max_nesting_depth,
        )?;
        let out = target.run(child_ctx, input).await?;
        budget.record_usage(out.usage, 0.0)?;
        Ok(out)
    }

    /// Spawns a member as an asynchronous background sub-agent with inherited least-privilege context
    /// and a linked child `CancellationToken`.
    pub fn spawn_background(
        &self,
        member_id: &str,
        parent_ctx: &RunContext,
        input: RunInput,
    ) -> Result<BackgroundSubAgentHandle, RagoError> {
        let target = self.member(member_id).ok_or_else(|| {
            RagoError::InvalidSpec(format!("background member '{member_id}' not found"))
        })?;
        let budget = BudgetTracker::from_spec(&self.budget_spec);
        let child_ctx = derive_child_context(
            parent_ctx,
            self.allowed_capabilities.as_ref(),
            target.capabilities(),
            &budget,
            self.max_nesting_depth,
        )?;
        let cancel = child_ctx.cancel.clone();
        let child_input = build_child_input(self.context_mode, &input, input.message.clone());

        let handle = tokio::spawn(async move { target.run(child_ctx, child_input).await });
        Ok(BackgroundSubAgentHandle {
            member_id: member_id.to_string(),
            cancel,
            handle,
        })
    }
}

#[async_trait]
impl Member for Team {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &[ToolCapability] {
        &self.aggregated_caps
    }

    #[tracing::instrument(skip_all, fields(team_id = %self.id, mode = ?self.mode, run_id = %ctx.run_id))]
    async fn run(&self, ctx: RunContext, input: RunInput) -> Result<RunOutput, RagoError> {
        let mut stream = self.run_stream(ctx, input).await?;
        let mut final_output: Option<RunOutput> = None;
        while let Some(evt) = stream.next().await {
            if let RunEvent::RunCompleted { output } = evt? {
                final_output = Some(output);
            }
        }
        final_output.ok_or_else(|| {
            RagoError::Internal("team stream ended without RunCompleted event".to_string())
        })
    }

    #[tracing::instrument(skip_all, fields(team_id = %self.id, mode = ?self.mode, run_id = %ctx.run_id))]
    async fn run_stream(
        &self,
        ctx: RunContext,
        input: RunInput,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let team = self.clone();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let res = execute_team(&team, ctx, input, &tx).await;
            if let Err(err) = res {
                let _ = tx
                    .send(Ok(RunEvent::RunFailed {
                        error_code: err.safe_code().to_string(),
                        safe_message: err.to_string(),
                    }))
                    .await;
                let _ = tx.send(Err(err)).await;
            }
        });

        let stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(stream.boxed())
    }
}

async fn execute_team(
    team: &Team,
    parent_ctx: RunContext,
    input: RunInput,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(), RagoError> {
    let _ = tx
        .send(Ok(RunEvent::RunStarted {
            run_id: parent_ctx.run_id.clone(),
            session_id: parent_ctx.session_id.clone(),
            agent_id: team.id.clone(),
        }))
        .await;

    let mut effective_spec = team.budget_spec.clone();
    if let Some(v) = parent_ctx
        .metadata
        .get("rago.budget.max_turns")
        .and_then(|v| v.as_u64())
        && let Ok(turns) = u32::try_from(v)
    {
        effective_spec.max_turns = effective_spec.max_turns.min(turns);
    }
    if let Some(tokens) = parent_ctx
        .metadata
        .get("rago.budget.max_tokens")
        .and_then(|v| v.as_u64())
        && tokens > 0
    {
        effective_spec.max_tokens = if effective_spec.max_tokens == 0 {
            tokens
        } else {
            effective_spec.max_tokens.min(tokens)
        };
    }
    let team_budget = BudgetTracker::from_spec(&effective_spec);

    let output = match team.mode {
        TeamMode::Broadcast => run_broadcast(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Route => run_route(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Coordinate => run_coordinate(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Tasks => run_tasks(team, &parent_ctx, &input, &team_budget, tx).await?,
    };

    let _ = tx.send(Ok(RunEvent::RunCompleted { output })).await;
    Ok(())
}

async fn run_member_forwarding_events(
    parent_run_id: &str,
    member: &Arc<dyn Member>,
    child_ctx: RunContext,
    child_input: RunInput,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<RunOutput, RagoError> {
    let mut stream = member.run_stream(child_ctx, child_input).await?;
    let mut final_out = None;
    while let Some(evt_res) = stream.next().await {
        let evt = evt_res?;
        if let RunEvent::RunCompleted { ref output } = evt {
            final_out = Some(output.clone());
        }
        let _ = tx
            .send(Ok(RunEvent::SubAgentEvent {
                parent_run_id: parent_run_id.to_string(),
                child_agent_id: member.id().to_string(),
                event: Box::new(evt),
            }))
            .await;
    }
    final_out.ok_or_else(|| {
        RagoError::Internal(format!(
            "child member '{}' completed without RunOutput",
            member.id()
        ))
    })
}

fn charge_child_output(budget: &BudgetTracker, out: &RunOutput) -> Result<(), RagoError> {
    for _ in 0..out.turns.max(1) {
        budget.record_turn()?;
    }
    budget.record_usage(out.usage, 0.0)?;
    Ok(())
}

async fn run_broadcast(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<RunOutput, RagoError> {
    let mut futs = Vec::with_capacity(team.members.len());
    for member in &team.members {
        let child_ctx = derive_child_context(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            member.capabilities(),
            team_budget,
            team.max_nesting_depth,
        )?;
        let child_input = build_child_input(team.context_mode, input, input.message.clone());
        let m = Arc::clone(member);
        let parent_id = parent_ctx.run_id.clone();
        let tx_clone = tx.clone();
        futs.push(async move {
            let res =
                run_member_forwarding_events(&parent_id, &m, child_ctx, child_input, &tx_clone)
                    .await;
            (m.id().to_string(), res)
        });
    }

    let results = join_all(futs).await;
    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0u32;
    let mut sections = Vec::new();

    for (member_id, res) in results {
        let out = res?;
        charge_child_output(team_budget, &out)?;
        total_usage.add_assign(out.usage);
        total_turns = total_turns.saturating_add(out.turns);
        sections.push(format!("[{member_id}]: {}", out.text));
    }

    let combined = sections.join("\n\n");
    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: combined.clone(),
        }))
        .await;

    Ok(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: combined.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(combined),
        ],
        metadata: BTreeMap::new(),
    })
}

async fn run_route(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<RunOutput, RagoError> {
    let chosen_id = if let Some(router) = &team.router {
        router(input, &team.members)
    } else if let Some(leader) = &team.leader {
        let member_list: Vec<String> = team
            .members
            .iter()
            .map(|m| format!("{} ({})", m.id(), m.name()))
            .collect();
        let prompt = format!(
            "Choose exactly one member ID from [{}] for this request and reply with ONLY the member ID:\n{}",
            member_list.join(", "),
            input.message
        );
        let lctx = derive_child_context(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            team_budget,
            team.max_nesting_depth,
        )?;
        let decision = leader.run(lctx, RunInput::new(prompt)).await?;
        charge_child_output(team_budget, &decision)?;
        let raw = decision.text.trim().to_string();
        team.members
            .iter()
            .find(|m| raw.contains(m.id()))
            .map(|m| m.id().to_string())
            .unwrap_or_else(|| team.members[0].id().to_string())
    } else {
        team.members[0].id().to_string()
    };

    let target = team.member(&chosen_id).ok_or_else(|| {
        RagoError::InvalidSpec(format!("router selected unknown member '{chosen_id}'"))
    })?;

    let child_ctx = derive_child_context(
        parent_ctx,
        team.allowed_capabilities.as_ref(),
        target.capabilities(),
        team_budget,
        team.max_nesting_depth,
    )?;
    let child_input = build_child_input(team.context_mode, input, input.message.clone());
    let out = run_member_forwarding_events(&parent_ctx.run_id, &target, child_ctx, child_input, tx)
        .await?;
    charge_child_output(team_budget, &out)?;

    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: out.text.clone(),
        }))
        .await;
    Ok(out)
}

async fn run_coordinate(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<RunOutput, RagoError> {
    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0u32;
    let mut worker_reports = Vec::new();

    for member in &team.members {
        let child_ctx = derive_child_context(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            member.capabilities(),
            team_budget,
            team.max_nesting_depth,
        )?;
        let brief = format!(
            "Subtask for {} ({}):\n{}",
            member.id(),
            member.name(),
            input.message
        );
        let child_input = build_child_input(team.context_mode, input, brief);
        let out =
            run_member_forwarding_events(&parent_ctx.run_id, member, child_ctx, child_input, tx)
                .await?;
        charge_child_output(team_budget, &out)?;
        total_usage.add_assign(out.usage);
        total_turns = total_turns.saturating_add(out.turns);
        worker_reports.push(format!("[{}]: {}", member.id(), out.text));
    }

    let final_text = if let Some(leader) = &team.leader {
        let synth_prompt = format!(
            "Original request:\n{}\n\nMember reports:\n{}\n\nSynthesize a final unified response.",
            input.message,
            worker_reports.join("\n")
        );
        let leader_ctx = derive_child_context(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            team_budget,
            team.max_nesting_depth,
        )?;
        let synth = run_member_forwarding_events(
            &parent_ctx.run_id,
            leader,
            leader_ctx,
            RunInput::new(synth_prompt),
            tx,
        )
        .await?;
        charge_child_output(team_budget, &synth)?;
        total_usage.add_assign(synth.usage);
        total_turns = total_turns.saturating_add(synth.turns);
        synth.text
    } else {
        worker_reports.join("\n\n")
    };

    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: final_text.clone(),
        }))
        .await;

    Ok(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: final_text.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(final_text),
        ],
        metadata: BTreeMap::new(),
    })
}

async fn run_tasks(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<RunOutput, RagoError> {
    let run_key = parent_ctx.run_id.clone();
    let board = if let Some(shared) = &team.shared_task_board {
        // S11: Initialize a fresh isolated board scoped strictly to this run_id!
        shared.init_run(&run_key).await;
        shared.clone()
    } else {
        let initial_tasks = if team.tasks.is_empty() {
            team.members
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    TaskItem::new(format!("task_{}", i + 1), input.message.clone())
                        .with_assignee(m.id())
                })
                .collect()
        } else {
            team.tasks.clone()
        };
        let b = SharedTaskBoard::new(initial_tasks)?;
        b.init_run(&run_key).await;
        b
    };

    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0u32;

    while !board.all_finished_for_run(&run_key).await {
        let wave = board.ready_tasks_for_run(&run_key).await;
        if wave.is_empty() {
            return Err(RagoError::Internal(
                "TaskBoard deadlocked with unresolved dependencies".to_string(),
            ));
        }

        let mut futs = Vec::with_capacity(wave.len());
        for (idx, task) in wave.into_iter().enumerate() {
            board.mark_claimed_for_run(&run_key, &task.id).await;
            let member = task
                .assignee_id
                .as_deref()
                .and_then(|id| team.member(id))
                .unwrap_or_else(|| Arc::clone(&team.members[idx % team.members.len()]));

            let mut child_ctx = derive_child_context(
                parent_ctx,
                team.allowed_capabilities.as_ref(),
                member.capabilities(),
                team_budget,
                team.max_nesting_depth,
            )?;
            child_ctx.metadata.insert(
                crate::tasks::TEAM_RUN_ID_KEY.to_string(),
                serde_json::json!(run_key),
            );

            let dep_ctx = board.dependency_context_for_run(&run_key, &task).await;
            let brief = if dep_ctx.is_empty() {
                format!("Task [{}]: {}", task.id, task.description)
            } else {
                format!(
                    "Task [{}]: {}\n\nCompleted dependency outputs:\n{}",
                    task.id, task.description, dep_ctx
                )
            };
            let child_input = build_child_input(team.context_mode, input, brief);
            let parent_id = parent_ctx.run_id.clone();
            let tx_clone = tx.clone();

            futs.push(async move {
                let res = run_member_forwarding_events(
                    &parent_id,
                    &member,
                    child_ctx,
                    child_input,
                    &tx_clone,
                )
                .await;
                (task.id, res)
            });
        }

        let wave_results = join_all(futs).await;
        for (task_id, res) in wave_results {
            match res {
                Ok(out) => {
                    charge_child_output(team_budget, &out)?;
                    total_usage.add_assign(out.usage);
                    total_turns = total_turns.saturating_add(out.turns);
                    board.mark_done_for_run(&run_key, &task_id, out.text).await;
                }
                Err(err) => {
                    board
                        .mark_failed_for_run(&run_key, &task_id, err.to_string())
                        .await;
                    return Err(err);
                }
            }
        }
    }

    let summary = board
        .items_for_run(&run_key)
        .await
        .into_iter()
        .map(|t| format!("[{}]: {}", t.id, t.output.unwrap_or_default()))
        .collect::<Vec<_>>()
        .join("\n");

    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: summary.clone(),
        }))
        .await;

    Ok(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: summary.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(summary),
        ],
        metadata: BTreeMap::new(),
    })
}

/// Builds `Team` instances declaratively from `TeamSpec` (YAML/JSON/DB).
pub struct TeamFactory;

impl TeamFactory {
    pub fn from_spec(
        spec: &TeamSpec,
        registry: &HashMap<String, Arc<dyn Member>>,
    ) -> Result<Team, RagoError> {
        let mut members = Vec::with_capacity(spec.member_ids.len());
        for mid in &spec.member_ids {
            let m = registry.get(mid).ok_or_else(|| {
                RagoError::InvalidSpec(format!(
                    "TeamSpec '{}' references unknown member '{}'",
                    spec.id, mid
                ))
            })?;
            members.push(Arc::clone(m));
        }

        let mut team = Team::new(&spec.id, &spec.name, spec.mode.clone().into(), members)?
            .with_budget(spec.budget.clone());

        if let Some(leader_id) = &spec.leader_id {
            let leader = registry.get(leader_id).ok_or_else(|| {
                RagoError::InvalidSpec(format!(
                    "TeamSpec '{}' references unknown leader '{}'",
                    spec.id, leader_id
                ))
            })?;
            team = team.with_leader(Arc::clone(leader));
        }

        Ok(team)
    }
}
