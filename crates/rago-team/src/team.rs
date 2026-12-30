use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::future::join_all;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    BudgetSpec, Member, Message, RagoError, RunCheckpoint, RunContext, RunEvent, RunInput,
    RunOutput, Storage, TaintLevel, TeamModeSpec, TeamSpec, TokenUsage, ToolCapability,
};
use rago_security::{ApprovalDecision, BudgetTracker};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::autonomy::{
    ChildMemberOutcome, DelegateToMemberTool, DelegationPolicy, PausedChildInfo,
    collect_forwarded_stream_tracked, extract_output_cost,
};
use crate::context::{
    ContextMode, DEFAULT_MAX_NESTING_DEPTH, build_child_input, derive_child_context_with_options,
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

/// Controls how `TeamMode::Coordinate` assigns work when a leader is configured (#36).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoordinateStrategy {
    /// Leader inspects the roster, chooses only the needed members, writes tailored task briefs
    /// for each in JSON, executes them, and synthesizes the final response (Agno parity, default).
    #[default]
    LeaderPlanned,
    /// Legacy sequential pass: every member receives the request in order, then leader synthesizes.
    AllMembersThenSynthesize,
}

/// Failure resilience strategy for `Team` member execution (#38).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailurePolicy {
    /// Abort the entire team run on the first member error (default).
    #[default]
    FailFast,
    /// Keep completed member outputs, record failed members in metadata, and finish cleanly.
    ContinuePartial,
    /// Retry failed members up to `max_retries` times with exponential backoff; if still failing,
    /// abort unless `continue_on_exhausted` is true.
    Retry {
        max_retries: u32,
        backoff_ms: u64,
        continue_on_exhausted: bool,
    },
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlannedAssignment {
    member_id: String,
    task: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PausedTaskInfo {
    task_id: String,
    member_id: String,
    paused: PausedChildInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TeamCheckpointState {
    mode: String,
    original_input: RunInput,
    paused_member_id: String,
    child_checkpoint_id: String,
    /// Additional concurrent paused members (e.g., `Broadcast` with multiple HITL members — #60).
    #[serde(default)]
    pending_pauses: Vec<(String, PausedChildInfo)>,
    completed_reports: Vec<(String, String)>,
    remaining_assignments: Vec<PlannedAssignment>,
    /// Persisted DAG board state when `mode == "tasks"` paused for HITL approval (#70).
    #[serde(default)]
    paused_task_id: Option<String>,
    #[serde(default)]
    task_board_items: Vec<TaskItem>,
    #[serde(default)]
    pending_task_pauses: Vec<PausedTaskInfo>,
    #[serde(default)]
    partial_errors: BTreeMap<String, String>,
    /// Accumulated USD cost prior to this pause so resumed runs report full `rago.cost_usd` (#71).
    #[serde(default)]
    cost_usd_used: f64,
    total_usage: TokenUsage,
    total_turns: u32,
    effective_taint: TaintLevel,
}

enum TeamExecResult {
    Completed(RunOutput),
    Paused {
        checkpoint_id: String,
        paused: PausedChildInfo,
    },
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
    default_route_member: Option<String>,
    coordinate_strategy: CoordinateStrategy,
    failure_policy: FailurePolicy,
    tasks: Vec<TaskItem>,
    shared_task_board: Option<SharedTaskBoard>,
    storage: Option<Arc<dyn Storage>>,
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
            default_route_member: None,
            coordinate_strategy: CoordinateStrategy::LeaderPlanned,
            failure_policy: FailurePolicy::FailFast,
            tasks: Vec::new(),
            shared_task_board: None,
            storage: None,
            aggregated_caps: caps,
        })
    }

    /// Attaches durable `Storage` enabling Team-level HITL checkpoint pause & resume (#31).
    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Sets the coordination strategy for `TeamMode::Coordinate` (#36).
    pub fn with_coordinate_strategy(mut self, strategy: CoordinateStrategy) -> Self {
        self.coordinate_strategy = strategy;
        self
    }

    /// Configures error resilience (`FailFast`, `ContinuePartial`, or `Retry`) (#38).
    pub fn with_failure_policy(mut self, policy: FailurePolicy) -> Self {
        self.failure_policy = policy;
        self
    }

    /// Optional explicit fallback member for `TeamMode::Route` when leader output does not match
    /// any member ID. When unset (default), unmatched routes return `RagoError::InvalidSpec` (#37).
    pub fn with_default_route_member(mut self, member_id: impl Into<String>) -> Self {
        self.default_route_member = Some(member_id.into());
        self
    }

    /// Attaches a live `SharedTaskBoard` so worker/planner agents equipped with
    /// `AddTaskTool` / `ReopenTaskTool` can dynamically modify the DAG mid-flight.
    pub fn with_shared_task_board(mut self, board: SharedTaskBoard) -> Self {
        self.shared_task_board = Some(board);
        self
    }

    /// Creates a `DelegateToMemberTool` bound to this team's members, capabilities,
    /// nesting depth limit, and a per-run `BudgetTracker` for LLM-driven dynamic delegation.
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

    /// Resumes a paused Team HITL checkpoint after human approval (#31).
    pub async fn resume_with_approval(
        &self,
        ctx: RunContext,
        checkpoint_id: &str,
        decision: ApprovalDecision,
        feedback: Option<String>,
    ) -> Result<RunOutput, RagoError> {
        let decision_str = match decision {
            ApprovalDecision::ApproveOnce => "approve_once",
            ApprovalDecision::ApproveSession => "approve_session",
            ApprovalDecision::Deny => "deny",
        };
        let mut stream = self
            .resume_approval_stream(ctx, checkpoint_id, decision_str, feedback)
            .await?;
        let mut final_output = None;
        let mut paused_cp = None;
        while let Some(evt) = stream.next().await {
            match evt? {
                RunEvent::RunCompleted { output } => final_output = Some(output),
                RunEvent::RunPaused { checkpoint_id } => paused_cp = Some(checkpoint_id),
                _ => {}
            }
        }
        if let Some(output) = final_output {
            return Ok(output);
        }
        if let Some(checkpoint_id) = paused_cp {
            return Err(RagoError::ApprovalRequired { checkpoint_id });
        }
        Err(RagoError::Internal(
            "resumed team stream ended without RunCompleted or RunPaused event".to_string(),
        ))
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
        let child_ctx = derive_child_context_with_options(
            parent_ctx,
            self.allowed_capabilities.as_ref(),
            target.capabilities(),
            &budget,
            self.max_nesting_depth,
            self.context_mode,
            1,
        )?;
        let out = target.run(child_ctx, input).await?;
        budget.record_usage(out.usage, extract_output_cost(&out))?;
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
        let child_ctx = derive_child_context_with_options(
            parent_ctx,
            self.allowed_capabilities.as_ref(),
            target.capabilities(),
            &budget,
            self.max_nesting_depth,
            self.context_mode,
            1,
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
        let mut paused_cp: Option<String> = None;
        while let Some(evt) = stream.next().await {
            match evt? {
                RunEvent::RunCompleted { output } => final_output = Some(output),
                RunEvent::RunPaused { checkpoint_id } => paused_cp = Some(checkpoint_id),
                _ => {}
            }
        }
        if let Some(output) = final_output {
            return Ok(output);
        }
        if let Some(checkpoint_id) = paused_cp {
            return Err(RagoError::ApprovalRequired { checkpoint_id });
        }
        Err(RagoError::Internal(
            "team stream ended without RunCompleted or RunPaused event".to_string(),
        ))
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

    async fn resume_approval_stream(
        &self,
        mut ctx: RunContext,
        checkpoint_id: &str,
        decision: &str,
        feedback: Option<String>,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let storage = self.storage.as_ref().ok_or_else(|| {
            RagoError::Storage(
                "cannot resume Team checkpoint without configured Storage".to_string(),
            )
        })?;
        // S21: Verify tenant/subject/run ownership BEFORE atomically consuming the checkpoint.
        let cp = rago_core::take_checkpoint_verified(storage.as_ref(), checkpoint_id, &ctx).await?;
        let saved: TeamCheckpointState = serde_json::from_value(cp.state_json)?;
        ctx.run_id = cp.run_id;
        ctx.session_id = cp.session_id;
        ctx.tenant_id = cp.tenant_id;
        ctx.elevate_taint(cp.taint);
        ctx.elevate_data_classification(cp.data_classification);

        let team = self.clone();
        let decision_owned = decision.to_string();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let res = execute_resumed_team(&team, ctx, saved, &decision_owned, feedback, &tx).await;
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

fn effective_team_budget(team: &Team, parent_ctx: &RunContext) -> BudgetTracker {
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
    BudgetTracker::from_spec(&effective_spec)
}

async fn save_team_pause_checkpoint(
    team: &Team,
    parent_ctx: &RunContext,
    state: &TeamCheckpointState,
) -> Result<String, RagoError> {
    let Some(store) = &team.storage else {
        return Err(RagoError::Storage(
            "Team child paused for HITL approval, but Team has no configured Storage".to_string(),
        ));
    };
    let team_cp_id = format!("team_cp_{}", Uuid::new_v4());
    store
        .save_checkpoint(&RunCheckpoint {
            checkpoint_id: team_cp_id.clone(),
            run_id: parent_ctx.run_id.clone(),
            session_id: parent_ctx.session_id.clone(),
            tenant_id: parent_ctx.tenant_id.clone(),
            subject_id: parent_ctx.principal.as_ref().map(|p| p.subject_id.clone()),
            agent_id: team.id.clone(),
            state_json: serde_json::to_value(state)?,
            taint: state.effective_taint,
            data_classification: parent_ctx.data_classification,
            created_at: Utc::now(),
        })
        .await?;
    Ok(team_cp_id)
}

async fn emit_team_exec_result(
    res: TeamExecResult,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(), RagoError> {
    match res {
        TeamExecResult::Completed(output) => {
            let _ = tx.send(Ok(RunEvent::RunCompleted { output })).await;
        }
        TeamExecResult::Paused {
            checkpoint_id,
            paused,
        } => {
            let _ = tx
                .send(Ok(RunEvent::ApprovalRequired {
                    checkpoint_id: checkpoint_id.clone(),
                    tool_name: paused.tool_name,
                    capability: paused.capability,
                    summary: paused.summary,
                    diff_preview: paused.diff_preview,
                }))
                .await;
            let _ = tx.send(Ok(RunEvent::RunPaused { checkpoint_id })).await;
        }
    }
    Ok(())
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

    let team_budget = effective_team_budget(team, &parent_ctx);

    let res = match team.mode {
        TeamMode::Broadcast => run_broadcast(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Route => run_route(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Coordinate => run_coordinate(team, &parent_ctx, &input, &team_budget, tx).await?,
        TeamMode::Tasks => run_tasks(team, &parent_ctx, &input, &team_budget, tx).await?,
    };

    emit_team_exec_result(res, tx).await
}

async fn execute_resumed_team(
    team: &Team,
    parent_ctx: RunContext,
    mut saved: TeamCheckpointState,
    decision: &str,
    feedback: Option<String>,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(), RagoError> {
    let _ = tx
        .send(Ok(RunEvent::RunStarted {
            run_id: parent_ctx.run_id.clone(),
            session_id: parent_ctx.session_id.clone(),
            agent_id: team.id.clone(),
        }))
        .await;

    let team_budget = effective_team_budget(team, &parent_ctx);
    let paused_member = team.member(&saved.paused_member_id).ok_or_else(|| {
        RagoError::InvalidSpec(format!(
            "paused team member '{}' not found on resume",
            saved.paused_member_id
        ))
    })?;

    let child_ctx = derive_child_context_with_options(
        &parent_ctx,
        team.allowed_capabilities.as_ref(),
        paused_member.capabilities(),
        &team_budget,
        team.max_nesting_depth,
        team.context_mode,
        1,
    )?;

    let stream = paused_member
        .resume_approval_stream(child_ctx, &saved.child_checkpoint_id, decision, feedback)
        .await?;
    let (outcome, resumed_streamed_text) =
        collect_forwarded_stream_tracked(&parent_ctx.run_id, paused_member.id(), stream, tx)
            .await?;

    let resumed_out = match outcome {
        ChildMemberOutcome::Completed(out) => out,
        ChildMemberOutcome::Paused(paused) => {
            saved.child_checkpoint_id = paused.checkpoint_id.clone();
            saved.cost_usd_used += team_budget.snapshot().cost_usd_used;
            let team_cp_id = save_team_pause_checkpoint(team, &parent_ctx, &saved).await?;
            return emit_team_exec_result(
                TeamExecResult::Paused {
                    checkpoint_id: team_cp_id,
                    paused,
                },
                tx,
            )
            .await;
        }
    };

    charge_child_output(&team_budget, &resumed_out)?;
    saved.total_usage.add_assign(resumed_out.usage);
    saved.total_turns = saved.total_turns.saturating_add(resumed_out.turns);
    saved.effective_taint = saved
        .effective_taint
        .max(extract_output_taint(&resumed_out));

    if saved.mode == "route" {
        let mut out = resumed_out;
        out.metadata
            .insert("rago.taint".to_string(), json!(saved.effective_taint));
        out.metadata.insert(
            "rago.cost_usd".to_string(),
            json!(saved.cost_usd_used + team_budget.snapshot().cost_usd_used),
        );
        // #91a: Only emit fallback root TextDelta if the routed member did not already stream text.
        if !resumed_streamed_text && !out.text.is_empty() {
            let _ = tx
                .send(Ok(RunEvent::TextDelta {
                    text: out.text.clone(),
                }))
                .await;
        }
        return emit_team_exec_result(TeamExecResult::Completed(out), tx).await;
    }

    // #70: Full DAG checkpoint resumption for `TeamMode::Tasks`!
    // Restores the persisted `TaskBoard`, marks the resumed task `Done`, drains any sibling
    // concurrently paused tasks in the same wave, and executes all remaining dependent waves.
    if saved.mode == "tasks" {
        let run_key = parent_ctx.run_id.clone();
        let board = if let Some(shared) = &team.shared_task_board {
            shared
                .restore_run(&run_key, saved.task_board_items.clone())
                .await?;
            shared.clone()
        } else {
            let b = SharedTaskBoard::new(Vec::new())?;
            b.restore_run(&run_key, saved.task_board_items.clone())
                .await?;
            b
        };
        if let Some(ref tid) = saved.paused_task_id {
            board
                .mark_done_for_run(&run_key, tid, resumed_out.text.clone())
                .await;
        }
        if !saved.pending_task_pauses.is_empty() {
            let next_pause = saved.pending_task_pauses.remove(0);
            saved.task_board_items = board.items_for_run(&run_key).await;
            saved.paused_task_id = Some(next_pause.task_id);
            saved.paused_member_id = next_pause.member_id;
            saved.child_checkpoint_id = next_pause.paused.checkpoint_id.clone();
            saved.cost_usd_used += team_budget.snapshot().cost_usd_used;
            let team_cp_id = save_team_pause_checkpoint(team, &parent_ctx, &saved).await?;
            return emit_team_exec_result(
                TeamExecResult::Paused {
                    checkpoint_id: team_cp_id,
                    paused: next_pause.paused,
                },
                tx,
            )
            .await;
        }

        let res = run_tasks_waves(
            team,
            &parent_ctx,
            &saved.original_input,
            &board,
            &run_key,
            &team_budget,
            saved.cost_usd_used,
            saved.total_usage,
            saved.total_turns,
            saved.effective_taint,
            saved.partial_errors,
            tx,
        )
        .await?;
        return emit_team_exec_result(res, tx).await;
    }

    saved
        .completed_reports
        .push((saved.paused_member_id.clone(), resumed_out.text));

    // #60a: If additional members paused concurrently (e.g. Broadcast with multiple HITL agents),
    // promote the next paused member instead of dropping its pending approval and output!
    if !saved.pending_pauses.is_empty() {
        let (next_member_id, next_paused) = saved.pending_pauses.remove(0);
        saved.paused_member_id = next_member_id;
        saved.child_checkpoint_id = next_paused.checkpoint_id.clone();
        saved.cost_usd_used += team_budget.snapshot().cost_usd_used;
        let team_cp_id = save_team_pause_checkpoint(team, &parent_ctx, &saved).await?;
        return emit_team_exec_result(
            TeamExecResult::Paused {
                checkpoint_id: team_cp_id,
                paused: next_paused,
            },
            tx,
        )
        .await;
    }

    // Continue executing any remaining assignments sequentially (Coordinate / Broadcast tail).
    let remaining = std::mem::take(&mut saved.remaining_assignments);
    for (idx, assign) in remaining.iter().enumerate() {
        let Some(member) = team.member(&assign.member_id) else {
            return Err(RagoError::InvalidSpec(format!(
                "planned member '{}' not found",
                assign.member_id
            )));
        };
        let mut cctx = derive_child_context_with_options(
            &parent_ctx,
            team.allowed_capabilities.as_ref(),
            member.capabilities(),
            &team_budget,
            team.max_nesting_depth,
            team.context_mode,
            1,
        )?;
        cctx.elevate_taint(saved.effective_taint);
        let cinput = build_child_input(
            team.context_mode,
            &saved.original_input,
            assign.task.clone(),
        );
        match run_member_with_retry(
            &parent_ctx.run_id,
            &member,
            cctx,
            cinput,
            team.failure_policy,
            tx,
        )
        .await?
        {
            ChildMemberOutcome::Completed(out) => {
                charge_child_output(&team_budget, &out)?;
                saved.total_usage.add_assign(out.usage);
                saved.total_turns = saved.total_turns.saturating_add(out.turns);
                saved.effective_taint = saved.effective_taint.max(extract_output_taint(&out));
                saved
                    .completed_reports
                    .push((assign.member_id.clone(), out.text));
            }
            ChildMemberOutcome::Paused(paused) => {
                let next_state = TeamCheckpointState {
                    mode: saved.mode.clone(),
                    original_input: saved.original_input.clone(),
                    paused_member_id: assign.member_id.clone(),
                    child_checkpoint_id: paused.checkpoint_id.clone(),
                    pending_pauses: Vec::new(),
                    completed_reports: saved.completed_reports.clone(),
                    remaining_assignments: remaining[idx + 1..].to_vec(),
                    paused_task_id: None,
                    task_board_items: Vec::new(),
                    pending_task_pauses: Vec::new(),
                    partial_errors: BTreeMap::new(),
                    cost_usd_used: saved.cost_usd_used + team_budget.snapshot().cost_usd_used,
                    total_usage: saved.total_usage,
                    total_turns: saved.total_turns,
                    effective_taint: saved.effective_taint,
                };
                let team_cp_id = save_team_pause_checkpoint(team, &parent_ctx, &next_state).await?;
                return emit_team_exec_result(
                    TeamExecResult::Paused {
                        checkpoint_id: team_cp_id,
                        paused,
                    },
                    tx,
                )
                .await;
            }
        }
    }

    let formatted_reports: Vec<String> = saved
        .completed_reports
        .iter()
        .map(|(id, text)| format!("[{id}]: {text}"))
        .collect();

    let final_text = if saved.mode == "coordinate"
        && let Some(leader) = &team.leader
    {
        let synth_prompt = format!(
            "Original request:\n{}\n\nMember reports:\n{}\n\nSynthesize a final unified response.",
            saved.original_input.message,
            formatted_reports.join("\n")
        );
        let mut lctx = derive_child_context_with_options(
            &parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            &team_budget,
            team.max_nesting_depth,
            team.context_mode,
            1,
        )?;
        lctx.elevate_taint(saved.effective_taint);
        match run_member_with_retry(
            &parent_ctx.run_id,
            leader,
            lctx,
            RunInput::new(synth_prompt),
            team.failure_policy,
            tx,
        )
        .await?
        {
            ChildMemberOutcome::Completed(synth) => {
                charge_child_output(&team_budget, &synth)?;
                saved.total_usage.add_assign(synth.usage);
                saved.total_turns = saved.total_turns.saturating_add(synth.turns);
                saved.effective_taint = saved.effective_taint.max(extract_output_taint(&synth));
                synth.text
            }
            ChildMemberOutcome::Paused(paused) => {
                let next_state = TeamCheckpointState {
                    mode: "route".to_string(),
                    original_input: saved.original_input.clone(),
                    paused_member_id: leader.id().to_string(),
                    child_checkpoint_id: paused.checkpoint_id.clone(),
                    pending_pauses: Vec::new(),
                    completed_reports: saved.completed_reports,
                    remaining_assignments: Vec::new(),
                    paused_task_id: None,
                    task_board_items: Vec::new(),
                    pending_task_pauses: Vec::new(),
                    partial_errors: BTreeMap::new(),
                    cost_usd_used: saved.cost_usd_used + team_budget.snapshot().cost_usd_used,
                    total_usage: saved.total_usage,
                    total_turns: saved.total_turns,
                    effective_taint: saved.effective_taint,
                };
                let team_cp_id = save_team_pause_checkpoint(team, &parent_ctx, &next_state).await?;
                return emit_team_exec_result(
                    TeamExecResult::Paused {
                        checkpoint_id: team_cp_id,
                        paused,
                    },
                    tx,
                )
                .await;
            }
        }
    } else {
        formatted_reports.join("\n\n")
    };

    let mut metadata = BTreeMap::new();
    metadata.insert("rago.taint".to_string(), json!(saved.effective_taint));
    metadata.insert(
        "rago.cost_usd".to_string(),
        json!(saved.cost_usd_used + team_budget.snapshot().cost_usd_used),
    );
    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: final_text.clone(),
        }))
        .await;
    emit_team_exec_result(
        TeamExecResult::Completed(RunOutput {
            run_id: parent_ctx.run_id.clone(),
            text: final_text.clone(),
            usage: saved.total_usage,
            turns: saved.total_turns,
            messages: vec![
                Message::user(saved.original_input.message),
                Message::assistant(final_text),
            ],
            metadata,
        }),
        tx,
    )
    .await
}

fn extract_output_taint(out: &RunOutput) -> TaintLevel {
    out.metadata
        .get("rago.taint")
        .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
        .unwrap_or(TaintLevel::Trusted)
}

async fn run_member_with_retry(
    parent_run_id: &str,
    member: &Arc<dyn Member>,
    child_ctx: RunContext,
    child_input: RunInput,
    policy: FailurePolicy,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<ChildMemberOutcome, RagoError> {
    let (outcome, _) =
        run_member_with_retry_tracked(parent_run_id, member, child_ctx, child_input, policy, tx)
            .await?;
    Ok(outcome)
}

async fn run_member_with_retry_tracked(
    parent_run_id: &str,
    member: &Arc<dyn Member>,
    child_ctx: RunContext,
    child_input: RunInput,
    policy: FailurePolicy,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(ChildMemberOutcome, bool), RagoError> {
    let (max_retries, backoff_ms) = match policy {
        FailurePolicy::Retry {
            max_retries,
            backoff_ms,
            ..
        } => (max_retries, backoff_ms),
        _ => (0, 0),
    };

    let mut attempt = 0u32;
    loop {
        let stream_res = member
            .run_stream(child_ctx.clone(), child_input.clone())
            .await;
        let outcome_res = match stream_res {
            Ok(stream) => {
                collect_forwarded_stream_tracked(parent_run_id, member.id(), stream, tx).await
            }
            Err(e) => Err(e),
        };
        match outcome_res {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if attempt >= max_retries || matches!(err, RagoError::Cancelled) {
                    return Err(err);
                }
                attempt += 1;
                let delay = backoff_ms.saturating_mul(1u64 << attempt.min(5));
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
        }
    }
}

fn charge_child_output(budget: &BudgetTracker, out: &RunOutput) -> Result<(), RagoError> {
    for _ in 0..out.turns.max(1) {
        budget.record_turn()?;
    }
    budget.record_usage(out.usage, extract_output_cost(out))?;
    Ok(())
}

async fn run_broadcast(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<TeamExecResult, RagoError> {
    let fanout = team.members.len().max(1);
    let mut futs = Vec::with_capacity(fanout);
    for member in &team.members {
        let child_ctx = derive_child_context_with_options(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            member.capabilities(),
            team_budget,
            team.max_nesting_depth,
            team.context_mode,
            fanout,
        )?;
        let child_input = build_child_input(team.context_mode, input, input.message.clone());
        let m = Arc::clone(member);
        let parent_id = parent_ctx.run_id.clone();
        let tx_clone = tx.clone();
        let policy = team.failure_policy;
        futs.push(async move {
            let res =
                run_member_with_retry(&parent_id, &m, child_ctx, child_input, policy, &tx_clone)
                    .await;
            (m.id().to_string(), res)
        });
    }

    let results = join_all(futs).await;
    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0u32;
    let mut sections = Vec::new();
    let mut completed_reports = Vec::new();
    let mut partial_errors: BTreeMap<String, String> = BTreeMap::new();
    let mut effective_taint = parent_ctx.taint;
    let mut paused_members: Vec<(String, PausedChildInfo)> = Vec::new();

    let allow_partial = matches!(
        team.failure_policy,
        FailurePolicy::ContinuePartial
            | FailurePolicy::Retry {
                continue_on_exhausted: true,
                ..
            }
    );

    for (member_id, res) in results {
        match res {
            Ok(ChildMemberOutcome::Completed(out)) => {
                charge_child_output(team_budget, &out)?;
                total_usage.add_assign(out.usage);
                total_turns = total_turns.saturating_add(out.turns);
                effective_taint = effective_taint.max(extract_output_taint(&out));
                completed_reports.push((member_id.clone(), out.text.clone()));
                sections.push(format!("[{member_id}]: {}", out.text));
            }
            Ok(ChildMemberOutcome::Paused(paused)) => {
                // #60a: Preserve EVERY concurrently paused member so none are lost on resume!
                paused_members.push((member_id, paused));
            }
            Err(err) => {
                if allow_partial {
                    partial_errors.insert(member_id.clone(), err.to_string());
                    sections.push(format!("[{member_id} ERROR]: {err}"));
                } else {
                    return Err(err);
                }
            }
        }
    }

    if !paused_members.is_empty() {
        let (paused_member_id, paused) = paused_members.remove(0);
        let state = TeamCheckpointState {
            mode: "broadcast".to_string(),
            original_input: input.clone(),
            paused_member_id,
            child_checkpoint_id: paused.checkpoint_id.clone(),
            pending_pauses: paused_members,
            completed_reports,
            remaining_assignments: Vec::new(),
            paused_task_id: None,
            task_board_items: Vec::new(),
            pending_task_pauses: Vec::new(),
            partial_errors: BTreeMap::new(),
            cost_usd_used: team_budget.snapshot().cost_usd_used,
            total_usage,
            total_turns,
            effective_taint,
        };
        let cp_id = save_team_pause_checkpoint(team, parent_ctx, &state).await?;
        return Ok(TeamExecResult::Paused {
            checkpoint_id: cp_id,
            paused,
        });
    }

    let combined = sections.join("\n\n");
    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: combined.clone(),
        }))
        .await;

    let mut metadata = BTreeMap::new();
    metadata.insert("rago.taint".to_string(), json!(effective_taint));
    metadata.insert(
        "rago.cost_usd".to_string(),
        json!(team_budget.snapshot().cost_usd_used),
    );
    if !partial_errors.is_empty() {
        metadata.insert("rago.partial_errors".to_string(), json!(partial_errors));
    }

    Ok(TeamExecResult::Completed(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: combined.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(combined),
        ],
        metadata,
    }))
}

/// Strictly resolves a leader's routing text to an exact member ID (#37):
/// 1. JSON `{"member_id": "..."}`
/// 2. Exact trimmed case-insensitive match (stripping backticks/quotes)
/// 3. Whole-token boundary match ordered by descending ID length (`billing_vip` beats `billing`)
/// 4. Explicit fallback if configured; otherwise `Err(RagoError::InvalidSpec)`.
pub fn resolve_route_member(
    raw: &str,
    members: &[Arc<dyn Member>],
    default_fallback: Option<&str>,
) -> Result<String, RagoError> {
    let trimmed = raw.trim();

    // 1. JSON object with `member_id`
    if let Some(json_str) = extract_json_object(trimmed)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str)
        && let Some(id) = val.get("member_id").and_then(serde_json::Value::as_str)
        && let Some(m) = members
            .iter()
            .find(|m| m.id().eq_ignore_ascii_case(id.trim()))
    {
        return Ok(m.id().to_string());
    }

    // 2. Exact trimmed match (stripping surrounding quotes/backticks/punctuation)
    let cleaned = trimmed
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '.' | ':' | ' '))
        .trim();
    if let Some(m) = members
        .iter()
        .find(|m| m.id().eq_ignore_ascii_case(cleaned))
    {
        return Ok(m.id().to_string());
    }

    // 3. Whole-token match sorted by longest ID first so `billing_vip` beats `billing`!
    let mut by_len: Vec<&Arc<dyn Member>> = members.iter().collect();
    by_len.sort_by_key(|a| std::cmp::Reverse(a.id().len()));
    let lower_raw = trimmed.to_lowercase();
    for m in by_len {
        let needle = m.id().to_lowercase();
        if contains_whole_identifier(&lower_raw, &needle) {
            return Ok(m.id().to_string());
        }
    }

    if let Some(fb) = default_fallback
        && let Some(m) = members.iter().find(|m| m.id() == fb)
    {
        return Ok(m.id().to_string());
    }

    Err(RagoError::InvalidSpec(format!(
        "router leader response '{trimmed}' did not match any team member"
    )))
}

fn contains_whole_identifier(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs = offset + pos;
        let end = abs + needle.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start {
        Some(&text[start..=end])
    } else {
        None
    }
}

fn parse_coordinate_plan(raw: &str, members: &[Arc<dyn Member>]) -> Option<Vec<PlannedAssignment>> {
    let json_str = extract_json_object(raw)?;
    let val: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let arr = val.get("assignments")?.as_array()?;
    let mut assignments = Vec::new();
    for item in arr {
        let mid = item.get("member_id")?.as_str()?.trim();
        let task = item.get("task")?.as_str()?.trim();
        if task.is_empty() {
            continue;
        }
        if let Some(m) = members.iter().find(|m| m.id().eq_ignore_ascii_case(mid)) {
            assignments.push(PlannedAssignment {
                member_id: m.id().to_string(),
                task: task.to_string(),
            });
        }
    }
    if assignments.is_empty() {
        None
    } else {
        Some(assignments)
    }
}

async fn run_route(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<TeamExecResult, RagoError> {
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
        let lctx = derive_child_context_with_options(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            team_budget,
            team.max_nesting_depth,
            ContextMode::Isolated,
            1,
        )?;
        let decision = leader.run(lctx, RunInput::new(prompt)).await?;
        charge_child_output(team_budget, &decision)?;
        resolve_route_member(
            &decision.text,
            &team.members,
            team.default_route_member.as_deref(),
        )?
    } else {
        team.members[0].id().to_string()
    };

    let target = team.member(&chosen_id).ok_or_else(|| {
        RagoError::InvalidSpec(format!("router selected unknown member '{chosen_id}'"))
    })?;

    let child_ctx = derive_child_context_with_options(
        parent_ctx,
        team.allowed_capabilities.as_ref(),
        target.capabilities(),
        team_budget,
        team.max_nesting_depth,
        team.context_mode,
        1,
    )?;
    let child_input = build_child_input(team.context_mode, input, input.message.clone());
    match run_member_with_retry_tracked(
        &parent_ctx.run_id,
        &target,
        child_ctx,
        child_input,
        team.failure_policy,
        tx,
    )
    .await?
    {
        (ChildMemberOutcome::Completed(mut out), target_streamed_text) => {
            charge_child_output(team_budget, &out)?;
            let eff_taint = parent_ctx.taint.max(extract_output_taint(&out));
            out.metadata
                .insert("rago.taint".to_string(), json!(eff_taint));
            out.metadata.insert(
                "rago.cost_usd".to_string(),
                json!(team_budget.snapshot().cost_usd_used),
            );
            // #91a: Only emit fallback root TextDelta when the routed member did NOT stream text,
            // preventing duplicated text on AG-UI / SSE consumers!
            if !target_streamed_text && !out.text.is_empty() {
                let _ = tx
                    .send(Ok(RunEvent::TextDelta {
                        text: out.text.clone(),
                    }))
                    .await;
            }
            Ok(TeamExecResult::Completed(out))
        }
        (ChildMemberOutcome::Paused(paused), _) => {
            let state = TeamCheckpointState {
                mode: "route".to_string(),
                original_input: input.clone(),
                paused_member_id: target.id().to_string(),
                child_checkpoint_id: paused.checkpoint_id.clone(),
                pending_pauses: Vec::new(),
                completed_reports: Vec::new(),
                remaining_assignments: Vec::new(),
                paused_task_id: None,
                task_board_items: Vec::new(),
                pending_task_pauses: Vec::new(),
                partial_errors: BTreeMap::new(),
                cost_usd_used: team_budget.snapshot().cost_usd_used,
                total_usage: TokenUsage::default(),
                total_turns: 0,
                effective_taint: parent_ctx.taint,
            };
            let cp_id = save_team_pause_checkpoint(team, parent_ctx, &state).await?;
            Ok(TeamExecResult::Paused {
                checkpoint_id: cp_id,
                paused,
            })
        }
    }
}

async fn run_coordinate(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<TeamExecResult, RagoError> {
    let mut total_usage = TokenUsage::default();
    let mut total_turns = 0u32;
    let mut effective_taint = parent_ctx.taint;

    // #36: Leader-planned coordination: ask leader to pick needed members & write tailored tasks.
    let assignments: Vec<PlannedAssignment> = if team.coordinate_strategy
        == CoordinateStrategy::LeaderPlanned
        && let Some(leader) = &team.leader
    {
        let roster: Vec<String> = team
            .members
            .iter()
            .map(|m| format!("- id='{}', name='{}'", m.id(), m.name()))
            .collect();
        let plan_prompt = format!(
            "You are the team leader. Available members:\n{}\n\nUser request:\n{}\n\nSelect ONLY the members needed and assign each a specific subtask. Reply with JSON: {{\"assignments\": [{{\"member_id\": \"...\", \"task\": \"...\"}}]}}",
            roster.join("\n"),
            input.message
        );
        let lctx = derive_child_context_with_options(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            team_budget,
            team.max_nesting_depth,
            ContextMode::Isolated,
            1,
        )?;
        let plan_out = leader.run(lctx, RunInput::new(plan_prompt)).await?;
        charge_child_output(team_budget, &plan_out)?;
        total_usage.add_assign(plan_out.usage);
        total_turns = total_turns.saturating_add(plan_out.turns);

        if let Some(planned) = parse_coordinate_plan(&plan_out.text, &team.members) {
            planned
        } else {
            // Graceful fallback when model replies without JSON plan
            team.members
                .iter()
                .map(|m| PlannedAssignment {
                    member_id: m.id().to_string(),
                    task: format!("Subtask for {} ({}):\n{}", m.id(), m.name(), input.message),
                })
                .collect()
        }
    } else {
        team.members
            .iter()
            .map(|m| PlannedAssignment {
                member_id: m.id().to_string(),
                task: format!("Subtask for {} ({}):\n{}", m.id(), m.name(), input.message),
            })
            .collect()
    };

    let mut completed_reports: Vec<(String, String)> = Vec::new();
    let mut partial_errors: BTreeMap<String, String> = BTreeMap::new();
    let allow_partial = matches!(
        team.failure_policy,
        FailurePolicy::ContinuePartial
            | FailurePolicy::Retry {
                continue_on_exhausted: true,
                ..
            }
    );

    for (idx, assign) in assignments.iter().enumerate() {
        let Some(member) = team.member(&assign.member_id) else {
            continue;
        };
        let mut child_ctx = derive_child_context_with_options(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            member.capabilities(),
            team_budget,
            team.max_nesting_depth,
            team.context_mode,
            1,
        )?;
        child_ctx.elevate_taint(effective_taint);
        let child_input = build_child_input(team.context_mode, input, assign.task.clone());
        match run_member_with_retry(
            &parent_ctx.run_id,
            &member,
            child_ctx,
            child_input,
            team.failure_policy,
            tx,
        )
        .await
        {
            Ok(ChildMemberOutcome::Completed(out)) => {
                charge_child_output(team_budget, &out)?;
                total_usage.add_assign(out.usage);
                total_turns = total_turns.saturating_add(out.turns);
                effective_taint = effective_taint.max(extract_output_taint(&out));
                completed_reports.push((member.id().to_string(), out.text));
            }
            Ok(ChildMemberOutcome::Paused(paused)) => {
                let state = TeamCheckpointState {
                    mode: "coordinate".to_string(),
                    original_input: input.clone(),
                    paused_member_id: member.id().to_string(),
                    child_checkpoint_id: paused.checkpoint_id.clone(),
                    pending_pauses: Vec::new(),
                    completed_reports,
                    remaining_assignments: assignments[idx + 1..].to_vec(),
                    paused_task_id: None,
                    task_board_items: Vec::new(),
                    pending_task_pauses: Vec::new(),
                    partial_errors: BTreeMap::new(),
                    cost_usd_used: team_budget.snapshot().cost_usd_used,
                    total_usage,
                    total_turns,
                    effective_taint,
                };
                let cp_id = save_team_pause_checkpoint(team, parent_ctx, &state).await?;
                return Ok(TeamExecResult::Paused {
                    checkpoint_id: cp_id,
                    paused,
                });
            }
            Err(err) => {
                if allow_partial {
                    partial_errors.insert(member.id().to_string(), err.to_string());
                    completed_reports.push((member.id().to_string(), format!("ERROR: {err}")));
                } else {
                    return Err(err);
                }
            }
        }
    }

    let worker_reports: Vec<String> = completed_reports
        .iter()
        .map(|(id, text)| format!("[{id}]: {text}"))
        .collect();

    let final_text = if let Some(leader) = &team.leader {
        let synth_prompt = format!(
            "Original request:\n{}\n\nMember reports:\n{}\n\nSynthesize a final unified response.",
            input.message,
            worker_reports.join("\n")
        );
        let mut lctx = derive_child_context_with_options(
            parent_ctx,
            team.allowed_capabilities.as_ref(),
            leader.capabilities(),
            team_budget,
            team.max_nesting_depth,
            team.context_mode,
            1,
        )?;
        lctx.elevate_taint(effective_taint);
        match run_member_with_retry(
            &parent_ctx.run_id,
            leader,
            lctx,
            RunInput::new(synth_prompt),
            team.failure_policy,
            tx,
        )
        .await?
        {
            ChildMemberOutcome::Completed(synth) => {
                charge_child_output(team_budget, &synth)?;
                total_usage.add_assign(synth.usage);
                total_turns = total_turns.saturating_add(synth.turns);
                effective_taint = effective_taint.max(extract_output_taint(&synth));
                synth.text
            }
            ChildMemberOutcome::Paused(paused) => {
                let state = TeamCheckpointState {
                    mode: "route".to_string(),
                    original_input: input.clone(),
                    paused_member_id: leader.id().to_string(),
                    child_checkpoint_id: paused.checkpoint_id.clone(),
                    pending_pauses: Vec::new(),
                    completed_reports,
                    remaining_assignments: Vec::new(),
                    paused_task_id: None,
                    task_board_items: Vec::new(),
                    pending_task_pauses: Vec::new(),
                    partial_errors: BTreeMap::new(),
                    cost_usd_used: team_budget.snapshot().cost_usd_used,
                    total_usage,
                    total_turns,
                    effective_taint,
                };
                let cp_id = save_team_pause_checkpoint(team, parent_ctx, &state).await?;
                return Ok(TeamExecResult::Paused {
                    checkpoint_id: cp_id,
                    paused,
                });
            }
        }
    } else {
        worker_reports.join("\n\n")
    };

    let _ = tx
        .send(Ok(RunEvent::TextDelta {
            text: final_text.clone(),
        }))
        .await;

    let mut metadata = BTreeMap::new();
    metadata.insert("rago.taint".to_string(), json!(effective_taint));
    metadata.insert(
        "rago.cost_usd".to_string(),
        json!(team_budget.snapshot().cost_usd_used),
    );
    if !partial_errors.is_empty() {
        metadata.insert("rago.partial_errors".to_string(), json!(partial_errors));
    }

    Ok(TeamExecResult::Completed(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: final_text.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(final_text),
        ],
        metadata,
    }))
}

async fn run_tasks(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    team_budget: &BudgetTracker,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<TeamExecResult, RagoError> {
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

    run_tasks_waves(
        team,
        parent_ctx,
        input,
        &board,
        &run_key,
        team_budget,
        0.0,
        TokenUsage::default(),
        0,
        parent_ctx.taint,
        BTreeMap::new(),
        tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_tasks_waves(
    team: &Team,
    parent_ctx: &RunContext,
    input: &RunInput,
    board: &SharedTaskBoard,
    run_key: &str,
    team_budget: &BudgetTracker,
    prior_cost_usd: f64,
    mut total_usage: TokenUsage,
    mut total_turns: u32,
    mut effective_taint: TaintLevel,
    mut partial_errors: BTreeMap<String, String>,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<TeamExecResult, RagoError> {
    let allow_partial = matches!(
        team.failure_policy,
        FailurePolicy::ContinuePartial
            | FailurePolicy::Retry {
                continue_on_exhausted: true,
                ..
            }
    );

    while !board.all_finished_for_run(run_key).await {
        let wave = board.ready_tasks_for_run(run_key).await;
        if wave.is_empty() {
            if allow_partial && !partial_errors.is_empty() {
                break;
            }
            return Err(RagoError::Internal(
                "TaskBoard deadlocked with unresolved dependencies".to_string(),
            ));
        }

        let fanout = wave.len().max(1);
        let mut futs = Vec::with_capacity(fanout);
        for (idx, task) in wave.into_iter().enumerate() {
            board.mark_claimed_for_run(run_key, &task.id).await;
            let member = task
                .assignee_id
                .as_deref()
                .and_then(|id| team.member(id))
                .unwrap_or_else(|| Arc::clone(&team.members[idx % team.members.len()]));

            let mut child_ctx = derive_child_context_with_options(
                parent_ctx,
                team.allowed_capabilities.as_ref(),
                member.capabilities(),
                team_budget,
                team.max_nesting_depth,
                team.context_mode,
                fanout,
            )?;
            child_ctx.elevate_taint(effective_taint);
            child_ctx
                .metadata
                .insert(crate::tasks::TEAM_RUN_ID_KEY.to_string(), json!(run_key));

            let dep_ctx = board.dependency_context_for_run(run_key, &task).await;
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
            let policy = team.failure_policy;

            futs.push(async move {
                let mid = member.id().to_string();
                let res = run_member_with_retry(
                    &parent_id,
                    &member,
                    child_ctx,
                    child_input,
                    policy,
                    &tx_clone,
                )
                .await;
                (task.id, mid, res)
            });
        }

        let wave_results = join_all(futs).await;
        let mut wave_pauses: Vec<PausedTaskInfo> = Vec::new();
        for (task_id, member_id, res) in wave_results {
            match res {
                Ok(ChildMemberOutcome::Completed(out)) => {
                    charge_child_output(team_budget, &out)?;
                    total_usage.add_assign(out.usage);
                    total_turns = total_turns.saturating_add(out.turns);
                    effective_taint = effective_taint.max(extract_output_taint(&out));
                    board.mark_done_for_run(run_key, &task_id, out.text).await;
                }
                Ok(ChildMemberOutcome::Paused(paused)) => {
                    wave_pauses.push(PausedTaskInfo {
                        task_id,
                        member_id,
                        paused,
                    });
                }
                Err(err) => {
                    board
                        .mark_failed_for_run(run_key, &task_id, err.to_string())
                        .await;
                    if allow_partial {
                        partial_errors.insert(task_id, err.to_string());
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        // #70: Process ALL wave results first so sibling completions are persisted on the board,
        // and preserve ALL concurrently paused tasks so none are dropped on resume!
        if !wave_pauses.is_empty() {
            let first = wave_pauses.remove(0);
            let board_items = board.items_for_run(run_key).await;
            let completed_reports: Vec<(String, String)> = board_items
                .iter()
                .filter_map(|t| t.output.as_ref().map(|o| (t.id.clone(), o.clone())))
                .collect();
            let state = TeamCheckpointState {
                mode: "tasks".to_string(),
                original_input: input.clone(),
                paused_member_id: first.member_id,
                child_checkpoint_id: first.paused.checkpoint_id.clone(),
                pending_pauses: Vec::new(),
                completed_reports,
                remaining_assignments: Vec::new(),
                paused_task_id: Some(first.task_id),
                task_board_items: board_items,
                pending_task_pauses: wave_pauses,
                partial_errors,
                cost_usd_used: prior_cost_usd + team_budget.snapshot().cost_usd_used,
                total_usage,
                total_turns,
                effective_taint,
            };
            let cp_id = save_team_pause_checkpoint(team, parent_ctx, &state).await?;
            return Ok(TeamExecResult::Paused {
                checkpoint_id: cp_id,
                paused: first.paused,
            });
        }
    }

    let summary = board
        .items_for_run(run_key)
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

    let mut metadata = BTreeMap::new();
    metadata.insert("rago.taint".to_string(), json!(effective_taint));
    metadata.insert(
        "rago.cost_usd".to_string(),
        json!(prior_cost_usd + team_budget.snapshot().cost_usd_used),
    );
    if !partial_errors.is_empty() {
        metadata.insert("rago.partial_errors".to_string(), json!(partial_errors));
    }

    Ok(TeamExecResult::Completed(RunOutput {
        run_id: parent_ctx.run_id.clone(),
        text: summary.clone(),
        usage: total_usage,
        turns: total_turns,
        messages: vec![
            Message::user(input.message.clone()),
            Message::assistant(summary),
        ],
        metadata,
    }))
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
