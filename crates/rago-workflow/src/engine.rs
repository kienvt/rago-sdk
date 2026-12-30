use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::Future;
use futures::future::join_all;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    DataClassification, Member, Message, RagoError, RunCheckpoint, RunContext, RunEvent, RunInput,
    RunOutput, Storage, TaintLevel, TokenUsage, ToolCapability, WorkflowSpec,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

/// Information persisted when an inner `Step::Agent` or `Step::Team` pauses for HITL approval (#31).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PausedWorkflowStep {
    pub qualified_id: String,
    pub step_id: String,
    pub member_id: String,
    pub child_checkpoint_id: String,
    pub tool_name: String,
    pub capability: ToolCapability,
    pub summary: String,
    pub diff_preview: Option<String>,
}

/// Per-step timeout and retry policy (#38).
#[derive(Debug, Clone, Copy, Default)]
pub struct StepPolicy {
    pub timeout: Option<Duration>,
    pub max_retries: u32,
    pub backoff_ms: u64,
}

/// Strongly typed workflow state carried across steps and persisted in per-step checkpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowState<S> {
    pub data: S,
    #[serde(default)]
    pub step_outputs: BTreeMap<String, String>,
    #[serde(default)]
    pub completed_steps: BTreeSet<String>,
    #[serde(default)]
    pub total_usage: TokenUsage,
    /// Monotonic taint level propagated across workflow steps (S10).
    #[serde(default)]
    pub taint: TaintLevel,
    /// High-water mark data classification propagated across workflow steps (S10).
    #[serde(default)]
    pub data_classification: DataClassification,
    /// Populated when a child Agent/Team step pauses for HITL approval (#31).
    #[serde(default)]
    pub paused_step: Option<PausedWorkflowStep>,
    /// Additional parallel sibling branches that paused concurrently for HITL approval (#60).
    #[serde(default)]
    pub pending_paused_steps: Vec<PausedWorkflowStep>,
}

impl<S> WorkflowState<S> {
    pub fn new(data: S) -> Self {
        Self {
            data,
            step_outputs: BTreeMap::new(),
            completed_steps: BTreeSet::new(),
            total_usage: TokenUsage::default(),
            taint: TaintLevel::Trusted,
            data_classification: DataClassification::Level1Public,
            paused_step: None,
            pending_paused_steps: Vec::new(),
        }
    }
}

pub type PromptBuilder<S> = Arc<dyn Fn(&WorkflowState<S>) -> String + Send + Sync>;
pub type StatePredicate<S> = Arc<dyn Fn(&WorkflowState<S>) -> bool + Send + Sync>;
/// Custom reducer combining the pre-branch base state `S` and all parallel branch outputs `&[S]`.
pub type StateMerger<S> = Arc<dyn Fn(&S, &[S]) -> S + Send + Sync>;
pub type AsyncStepFn<S> = Arc<
    dyn Fn(
            WorkflowState<S>,
        ) -> Pin<Box<dyn Future<Output = Result<WorkflowState<S>, RagoError>> + Send>>
        + Send
        + Sync,
>;

/// Deterministic composable workflow step covering Single Agents, Teams, pure Rust functions,
/// sequential chains, parallel fan-out, conditional branches, and bounded loops.
#[derive(Clone)]
pub enum Step<S> {
    Agent {
        id: String,
        member: Arc<dyn Member>,
        prompt: PromptBuilder<S>,
    },
    Team {
        id: String,
        member: Arc<dyn Member>,
        prompt: PromptBuilder<S>,
    },
    Fn {
        id: String,
        func: AsyncStepFn<S>,
    },
    Sequence {
        id: String,
        steps: Vec<Step<S>>,
    },
    Parallel {
        id: String,
        steps: Vec<Step<S>>,
    },
    /// Parallel fan-out with a custom strongly typed reducer merging branch states `S`.
    ParallelMerge {
        id: String,
        steps: Vec<Step<S>>,
        merger: StateMerger<S>,
    },
    Condition {
        id: String,
        predicate: StatePredicate<S>,
        then_branch: Box<Step<S>>,
        else_branch: Option<Box<Step<S>>>,
    },
    Loop {
        id: String,
        body: Box<Step<S>>,
        until: StatePredicate<S>,
        max_iters: usize,
    },
}

impl<S> Step<S> {
    pub fn id(&self) -> &str {
        match self {
            Self::Agent { id, .. }
            | Self::Team { id, .. }
            | Self::Fn { id, .. }
            | Self::Sequence { id, .. }
            | Self::Parallel { id, .. }
            | Self::ParallelMerge { id, .. }
            | Self::Condition { id, .. }
            | Self::Loop { id, .. } => id,
        }
    }

    fn collect_step_ids(&self, out: &mut Vec<String>) {
        out.push(self.id().to_string());
        match self {
            Self::Sequence { steps, .. }
            | Self::Parallel { steps, .. }
            | Self::ParallelMerge { steps, .. } => {
                for s in steps {
                    s.collect_step_ids(out);
                }
            }
            Self::Condition {
                then_branch,
                else_branch,
                ..
            } => {
                then_branch.collect_step_ids(out);
                if let Some(eb) = else_branch {
                    eb.collect_step_ids(out);
                }
            }
            Self::Loop { body, .. } => body.collect_step_ids(out),
            Self::Agent { .. } | Self::Team { .. } | Self::Fn { .. } => {}
        }
    }

    fn find_member(&self, member_id: &str) -> Option<Arc<dyn Member>> {
        match self {
            Self::Agent { member, .. } | Self::Team { member, .. } => {
                if member.id() == member_id {
                    Some(Arc::clone(member))
                } else {
                    None
                }
            }
            Self::Sequence { steps, .. }
            | Self::Parallel { steps, .. }
            | Self::ParallelMerge { steps, .. } => {
                steps.iter().find_map(|s| s.find_member(member_id))
            }
            Self::Condition {
                then_branch,
                else_branch,
                ..
            } => then_branch
                .find_member(member_id)
                .or_else(|| else_branch.as_ref().and_then(|e| e.find_member(member_id))),
            Self::Loop { body, .. } => body.find_member(member_id),
            Self::Fn { .. } => None,
        }
    }
}

/// Validates that no two steps share the same qualified ID within a workflow tree (#39).
pub fn validate_unique_step_ids<S>(root: &Step<S>) -> Result<(), RagoError> {
    fn walk<S>(step: &Step<S>, prefix: &str, seen: &mut HashSet<String>) -> Result<(), RagoError> {
        let q = if prefix.is_empty() {
            step.id().to_string()
        } else {
            format!("{prefix}/{}", step.id())
        };
        if !seen.insert(q.clone()) {
            return Err(RagoError::InvalidSpec(format!(
                "duplicate workflow step id '{q}' — step IDs must be unique within their scope"
            )));
        }
        match step {
            Step::Sequence { steps, .. }
            | Step::Parallel { steps, .. }
            | Step::ParallelMerge { steps, .. } => {
                for s in steps {
                    walk(s, &q, seen)?;
                }
            }
            Step::Condition {
                then_branch,
                else_branch,
                ..
            } => {
                walk(then_branch, &q, seen)?;
                if let Some(eb) = else_branch {
                    walk(eb, &q, seen)?;
                }
            }
            Step::Loop { body, .. } => walk(body, &q, seen)?,
            Step::Agent { .. } | Step::Team { .. } | Step::Fn { .. } => {}
        }
        Ok(())
    }

    let mut seen = HashSet::new();
    walk(root, "", &mut seen)
}

/// Deterministic Workflow Engine with per-step durable checkpointing to `Storage`.
#[derive(Clone)]
pub struct Workflow<S> {
    pub id: String,
    pub name: String,
    pub root: Step<S>,
    storage: Option<Arc<dyn Storage>>,
    default_step_policy: StepPolicy,
    step_policies: HashMap<String, StepPolicy>,
}

impl<S> Workflow<S>
where
    S: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    pub fn new(id: impl Into<String>, name: impl Into<String>, root: Step<S>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            root,
            storage: None,
            default_step_policy: StepPolicy::default(),
            step_policies: HashMap::new(),
        }
    }

    /// Validated constructor that rejects duplicate step IDs immediately (#39).
    pub fn try_new(
        id: impl Into<String>,
        name: impl Into<String>,
        root: Step<S>,
    ) -> Result<Self, RagoError> {
        validate_unique_step_ids(&root)?;
        Ok(Self::new(id, name, root))
    }

    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Sets default timeout & retry policy for all workflow steps (#38).
    pub fn with_default_step_policy(mut self, policy: StepPolicy) -> Self {
        self.default_step_policy = policy;
        self
    }

    /// Sets timeout & retry policy for a specific step ID (#38).
    pub fn with_step_policy(mut self, step_id: impl Into<String>, policy: StepPolicy) -> Self {
        self.step_policies.insert(step_id.into(), policy);
        self
    }

    fn policy_for(&self, step_id: &str) -> StepPolicy {
        self.step_policies
            .get(step_id)
            .copied()
            .unwrap_or(self.default_step_policy)
    }

    /// Runs the workflow from the beginning, saving a durable checkpoint after each completed step.
    pub async fn run(
        &self,
        ctx: &RunContext,
        initial_data: S,
    ) -> Result<WorkflowState<S>, RagoError> {
        validate_unique_step_ids(&self.root)?;
        let state = WorkflowState::new(initial_data);
        self.execute_step(&self.root, ctx, state, "", None, None)
            .await
    }

    /// Runs the workflow while streaming unified `RunEvent`s (including forwarded `SubAgentEvent`s
    /// and child `ApprovalRequired` HITL pauses — #31) for live TUI/SSE consumption.
    pub async fn run_stream(
        &self,
        ctx: RunContext,
        initial_data: S,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        validate_unique_step_ids(&self.root)?;
        let wf = self.clone();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let _ = tx
                .send(Ok(RunEvent::RunStarted {
                    run_id: ctx.run_id.clone(),
                    session_id: ctx.session_id.clone(),
                    agent_id: wf.id.clone(),
                }))
                .await;

            let initial = WorkflowState::new(initial_data);
            match wf
                .execute_step(&wf.root, &ctx, initial, "", Some(tx.clone()), None)
                .await
            {
                Ok(final_state) => {
                    wf.emit_stream_terminal(&ctx, final_state, &tx).await;
                }
                Err(err) => {
                    let _ = tx
                        .send(Ok(RunEvent::RunFailed {
                            error_code: err.safe_code().to_string(),
                            safe_message: err.to_string(),
                        }))
                        .await;
                    let _ = tx.send(Err(err)).await;
                }
            }
        });

        let stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(stream.boxed())
    }

    async fn emit_stream_terminal(
        &self,
        ctx: &RunContext,
        final_state: WorkflowState<S>,
        tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
    ) {
        if let Some(paused) = final_state.paused_step {
            let wf_cp_id = self.checkpoint_id_for_run(&ctx.run_id);
            let _ = tx
                .send(Ok(RunEvent::ApprovalRequired {
                    checkpoint_id: wf_cp_id.clone(),
                    tool_name: paused.tool_name,
                    capability: paused.capability,
                    summary: paused.summary,
                    diff_preview: paused.diff_preview,
                }))
                .await;
            let _ = tx
                .send(Ok(RunEvent::RunPaused {
                    checkpoint_id: wf_cp_id,
                }))
                .await;
            return;
        }
        let summary = final_state
            .step_outputs
            .iter()
            .map(|(k, v)| format!("[{k}]: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut metadata = BTreeMap::new();
        if let Ok(val) = serde_json::to_value(&final_state.data) {
            metadata.insert("rago.workflow.state".to_string(), val);
        }
        metadata.insert(
            "rago.taint".to_string(),
            serde_json::json!(final_state.taint),
        );
        let _ = tx
            .send(Ok(RunEvent::UsageUpdated {
                usage: final_state.total_usage,
                estimated_cost_usd: 0.0,
            }))
            .await;
        let _ = tx
            .send(Ok(RunEvent::RunCompleted {
                output: RunOutput {
                    run_id: ctx.run_id.clone(),
                    text: summary.clone(),
                    usage: final_state.total_usage,
                    turns: u32::try_from(final_state.completed_steps.len()).unwrap_or(u32::MAX),
                    messages: vec![Message::assistant(summary)],
                    metadata,
                },
            }))
            .await;
    }

    /// Resumes an interrupted or failed workflow run from its last saved per-step checkpoint in `Storage`.
    /// Steps already recorded in `completed_steps` (including completed sibling parallel branches — #32)
    /// are skipped deterministically.
    pub async fn resume(
        &self,
        checkpoint_id: &str,
        ctx: &RunContext,
    ) -> Result<WorkflowState<S>, RagoError> {
        validate_unique_step_ids(&self.root)?;
        let storage = self.storage.as_ref().ok_or_else(|| {
            RagoError::Storage("cannot resume workflow without configured Storage".to_string())
        })?;
        // S21: Verify tenant/subject ownership before returning or resuming workflow state.
        let cp = rago_core::load_checkpoint_verified(storage.as_ref(), checkpoint_id, ctx).await?;
        let state: WorkflowState<S> = serde_json::from_value(cp.state_json)?;
        self.execute_step(&self.root, ctx, state, "", None, None)
            .await
    }

    /// Resumes a workflow whose child Agent/Team step paused for HITL approval (#31),
    /// feeding the human `decision` (`"approve_once" | "approve_session" | "deny"`) directly
    /// into the exact paused child member and then continuing remaining workflow steps.
    pub async fn resume_with_approval(
        &self,
        checkpoint_id: &str,
        decision: &str,
        feedback: Option<String>,
        ctx: &RunContext,
    ) -> Result<WorkflowState<S>, RagoError> {
        validate_unique_step_ids(&self.root)?;
        let storage = self.storage.as_ref().ok_or_else(|| {
            RagoError::Storage("cannot resume workflow without configured Storage".to_string())
        })?;
        // S21: Verify tenant/subject ownership before returning or resuming workflow state.
        let cp = rago_core::load_checkpoint_verified(storage.as_ref(), checkpoint_id, ctx).await?;
        let mut state: WorkflowState<S> = serde_json::from_value(cp.state_json)?;
        let paused = state.paused_step.take().ok_or_else(|| {
            RagoError::InvalidSpec(format!(
                "workflow checkpoint '{checkpoint_id}' is not paused for HITL approval"
            ))
        })?;

        let member = self.root.find_member(&paused.member_id).ok_or_else(|| {
            RagoError::InvalidSpec(format!(
                "paused workflow member '{}' not found",
                paused.member_id
            ))
        })?;

        let mut step_ctx = ctx.clone();
        step_ctx.elevate_taint(state.taint);
        step_ctx.elevate_data_classification(state.data_classification);

        let stream = member
            .resume_approval_stream(step_ctx, &paused.child_checkpoint_id, decision, feedback)
            .await?;
        let outcome = collect_workflow_member_stream(
            &ctx.run_id,
            &paused.qualified_id,
            &paused.step_id,
            member.id(),
            stream,
            None,
        )
        .await?;

        match outcome {
            MemberStepOutcome::Completed(out) => {
                apply_member_output(&mut state, &paused.step_id, &paused.qualified_id, out);
                // #60b: If another parallel sibling branch ALREADY paused for HITL approval,
                // promote its existing child checkpoint to `paused_step` and return WITHOUT
                // re-executing `Step::Parallel` (so already-run tools in branch B never run twice!).
                if !state.pending_paused_steps.is_empty() {
                    state.paused_step = Some(state.pending_paused_steps.remove(0));
                    self.persist_checkpoint(ctx, &state).await?;
                    return Ok(state);
                }
                self.persist_checkpoint(ctx, &state).await?;
                self.execute_step(&self.root, ctx, state, "", None, None)
                    .await
            }
            MemberStepOutcome::Paused(next_paused) => {
                state.paused_step = Some(next_paused);
                self.persist_checkpoint(ctx, &state).await?;
                Ok(state)
            }
        }
    }

    pub fn checkpoint_id_for_run(&self, run_id: &str) -> String {
        format!("wf_{}_{}", self.id, run_id)
    }

    async fn persist_checkpoint(
        &self,
        ctx: &RunContext,
        state: &WorkflowState<S>,
    ) -> Result<(), RagoError> {
        let Some(store) = &self.storage else {
            return Ok(());
        };
        let cp = RunCheckpoint {
            checkpoint_id: self.checkpoint_id_for_run(&ctx.run_id),
            run_id: ctx.run_id.clone(),
            session_id: ctx.session_id.clone(),
            tenant_id: ctx.tenant_id.clone(),
            subject_id: ctx.principal.as_ref().map(|p| p.subject_id.clone()),
            agent_id: self.id.clone(),
            state_json: serde_json::to_value(state)?,
            taint: state.taint.max(ctx.taint),
            data_classification: state.data_classification.max(ctx.data_classification),
            created_at: Utc::now(),
        };
        store.save_checkpoint(&cp).await
    }

    /// Merges a completed branch step into the shared parallel checkpoint accumulator so
    /// sibling parallel branches NEVER overwrite each other's checkpoints (#32).
    async fn persist_or_merge_checkpoint(
        &self,
        ctx: &RunContext,
        state: &WorkflowState<S>,
        parallel_acc: Option<&Arc<AsyncMutex<WorkflowState<S>>>>,
    ) -> Result<(), RagoError> {
        if let Some(acc) = parallel_acc {
            let mut shared = acc.lock().await;
            for (k, v) in &state.step_outputs {
                shared.step_outputs.insert(k.clone(), v.clone());
            }
            for c in &state.completed_steps {
                shared.completed_steps.insert(c.clone());
            }
            shared.taint = shared.taint.max(state.taint);
            shared.data_classification = shared.data_classification.max(state.data_classification);
            if let Some(ref ps) = state.paused_step {
                enqueue_paused_step(&mut shared, ps.clone());
            }
            for extra in &state.pending_paused_steps {
                enqueue_paused_step(&mut shared, extra.clone());
            }
            self.persist_checkpoint(ctx, &shared).await
        } else {
            self.persist_checkpoint(ctx, state).await
        }
    }

    fn execute_step<'a>(
        &'a self,
        step: &'a Step<S>,
        ctx: &'a RunContext,
        mut state: WorkflowState<S>,
        scope_prefix: &'a str,
        tx: Option<mpsc::Sender<Result<RunEvent, RagoError>>>,
        parallel_acc: Option<Arc<AsyncMutex<WorkflowState<S>>>>,
    ) -> Pin<Box<dyn Future<Output = Result<WorkflowState<S>, RagoError>> + Send + 'a>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }
            if state.paused_step.is_some() {
                return Ok(state);
            }

            let qualified_id = if scope_prefix.is_empty() {
                step.id().to_string()
            } else {
                format!("{scope_prefix}/{}", step.id())
            };

            if state.completed_steps.contains(&qualified_id) {
                return Ok(state);
            }

            let step_policy = self.policy_for(step.id());

            match step {
                Step::Agent { id, member, prompt } | Step::Team { id, member, prompt } => {
                    let msg = prompt(&state);
                    let mut step_ctx = ctx.clone();
                    step_ctx.elevate_taint(state.taint);
                    step_ctx.elevate_data_classification(state.data_classification);

                    let outcome = run_member_step_with_policy(
                        &ctx.run_id,
                        &qualified_id,
                        id,
                        member,
                        step_ctx,
                        msg,
                        tx.as_ref(),
                        step_policy,
                    )
                    .await?;

                    match outcome {
                        MemberStepOutcome::Completed(out) => {
                            apply_member_output(&mut state, id, &qualified_id, out);
                            self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                                .await?;
                            Ok(state)
                        }
                        MemberStepOutcome::Paused(paused) => {
                            state.paused_step = Some(paused);
                            self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                                .await?;
                            Ok(state)
                        }
                    }
                }
                Step::Fn { id, func } => {
                    let mut attempt = 0u32;
                    let next_state = loop {
                        let fut = func(state.clone());
                        let res = if let Some(limit) = step_policy.timeout {
                            match tokio::time::timeout(limit, fut).await {
                                Ok(r) => r,
                                Err(_) => Err(RagoError::ToolTimeout {
                                    tool: format!("workflow_step:{id}"),
                                    timeout_secs: limit.as_secs(),
                                }),
                            }
                        } else {
                            fut.await
                        };
                        match res {
                            Ok(st) => break st,
                            Err(err) => {
                                if attempt >= step_policy.max_retries
                                    || matches!(err, RagoError::Cancelled)
                                {
                                    return Err(err);
                                }
                                attempt += 1;
                                let delay = step_policy
                                    .backoff_ms
                                    .saturating_mul(1u64 << attempt.min(5));
                                if delay > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay)).await;
                                }
                            }
                        }
                    };
                    state = next_state;
                    state.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                        .await?;
                    Ok(state)
                }
                Step::Sequence { steps, .. } => {
                    for sub in steps {
                        state = self
                            .execute_step(
                                sub,
                                ctx,
                                state,
                                &qualified_id,
                                tx.clone(),
                                parallel_acc.clone(),
                            )
                            .await?;
                        if state.paused_step.is_some() {
                            return Ok(state);
                        }
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                        .await?;
                    Ok(state)
                }
                Step::Parallel { steps, .. } => {
                    let base_usage = state.total_usage;
                    let base_data = state.data.clone();
                    let shared_acc = parallel_acc
                        .clone()
                        .unwrap_or_else(|| Arc::new(AsyncMutex::new(state.clone())));

                    let futs = steps.iter().map(|sub| {
                        let branch_state = state.clone();
                        let q = qualified_id.clone();
                        let tx_c = tx.clone();
                        let acc_c = Arc::clone(&shared_acc);
                        async move {
                            self.execute_step(sub, ctx, branch_state, &q, tx_c, Some(acc_c))
                                .await
                        }
                    });
                    let branch_results = join_all(futs).await;

                    // #32: Merge ALL succeeded branches BEFORE propagating any branch error,
                    // and persist that partial progress so `resume()` skips completed branches!
                    let mut merged = state;
                    let mut first_err: Option<RagoError> = None;
                    let mut branch_datas: Vec<S> = Vec::new();
                    for res in branch_results {
                        match res {
                            Ok(b) => {
                                branch_datas.push(b.data);
                                merge_branch_into(
                                    &mut merged,
                                    b.step_outputs,
                                    b.completed_steps,
                                    b.taint,
                                    b.data_classification,
                                    base_usage,
                                    b.total_usage,
                                );
                                if let Some(ps) = b.paused_step {
                                    enqueue_paused_step(&mut merged, ps);
                                }
                                for extra in b.pending_paused_steps {
                                    enqueue_paused_step(&mut merged, extra);
                                }
                            }
                            Err(err) => {
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }

                    // #40: Preserve branch `data` mutations via deterministic JSON-object diff merge.
                    if let Some(merged_data) = merge_json_object_data(&base_data, &branch_datas) {
                        merged.data = merged_data;
                    }

                    if let Some(err) = first_err {
                        // Persist completed sibling branches so resume ONLY re-runs the failed branch!
                        self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                            .await?;
                        return Err(err);
                    }
                    if merged.paused_step.is_some() {
                        self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                            .await?;
                        return Ok(merged);
                    }

                    merged.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                        .await?;
                    Ok(merged)
                }
                Step::ParallelMerge { steps, merger, .. } => {
                    let base_usage = state.total_usage;
                    let base_data = state.data.clone();
                    let shared_acc = parallel_acc
                        .clone()
                        .unwrap_or_else(|| Arc::new(AsyncMutex::new(state.clone())));

                    let futs = steps.iter().map(|sub| {
                        let branch_state = state.clone();
                        let q = qualified_id.clone();
                        let tx_c = tx.clone();
                        let acc_c = Arc::clone(&shared_acc);
                        async move {
                            self.execute_step(sub, ctx, branch_state, &q, tx_c, Some(acc_c))
                                .await
                        }
                    });
                    let branch_results = join_all(futs).await;

                    let mut merged = state;
                    let mut branch_datas = Vec::with_capacity(branch_results.len());
                    let mut first_err: Option<RagoError> = None;
                    for res in branch_results {
                        match res {
                            Ok(b) => {
                                branch_datas.push(b.data);
                                merge_branch_into(
                                    &mut merged,
                                    b.step_outputs,
                                    b.completed_steps,
                                    b.taint,
                                    b.data_classification,
                                    base_usage,
                                    b.total_usage,
                                );
                                if let Some(ps) = b.paused_step {
                                    enqueue_paused_step(&mut merged, ps);
                                }
                                for extra in b.pending_paused_steps {
                                    enqueue_paused_step(&mut merged, extra);
                                }
                            }
                            Err(err) => {
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }

                    if !branch_datas.is_empty() {
                        merged.data = merger(&base_data, &branch_datas);
                    }
                    if let Some(err) = first_err {
                        self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                            .await?;
                        return Err(err);
                    }
                    if merged.paused_step.is_some() {
                        self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                            .await?;
                        return Ok(merged);
                    }

                    merged.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &merged, parallel_acc.as_ref())
                        .await?;
                    Ok(merged)
                }
                Step::Condition {
                    predicate,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    if predicate(&state) {
                        state = self
                            .execute_step(
                                then_branch,
                                ctx,
                                state,
                                &qualified_id,
                                tx.clone(),
                                parallel_acc.clone(),
                            )
                            .await?;
                    } else if let Some(eb) = else_branch {
                        state = self
                            .execute_step(
                                eb,
                                ctx,
                                state,
                                &qualified_id,
                                tx.clone(),
                                parallel_acc.clone(),
                            )
                            .await?;
                    }
                    if state.paused_step.is_some() {
                        return Ok(state);
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                        .await?;
                    Ok(state)
                }
                Step::Loop {
                    body,
                    until,
                    max_iters,
                    ..
                } => {
                    let limit = (*max_iters).max(1);
                    for iter in 0..limit {
                        if until(&state) {
                            break;
                        }
                        let iter_scope = format!("{qualified_id}#iter{iter}");
                        state = self
                            .execute_step(
                                body,
                                ctx,
                                state,
                                &iter_scope,
                                tx.clone(),
                                parallel_acc.clone(),
                            )
                            .await?;
                        if state.paused_step.is_some() {
                            return Ok(state);
                        }
                        if until(&state) {
                            break;
                        }
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_or_merge_checkpoint(ctx, &state, parallel_acc.as_ref())
                        .await?;
                    Ok(state)
                }
            }
        })
    }
}

enum MemberStepOutcome {
    Completed(RunOutput),
    Paused(PausedWorkflowStep),
}

async fn collect_workflow_member_stream(
    parent_run_id: &str,
    qualified_id: &str,
    step_id: &str,
    member_id: &str,
    mut stream: BoxStream<'static, Result<RunEvent, RagoError>>,
    tx: Option<&mpsc::Sender<Result<RunEvent, RagoError>>>,
) -> Result<MemberStepOutcome, RagoError> {
    let mut final_out = None;
    let mut paused_step: Option<PausedWorkflowStep> = None;
    while let Some(evt_res) = stream.next().await {
        let evt = evt_res?;
        match &evt {
            RunEvent::RunCompleted { output } => {
                final_out = Some(output.clone());
            }
            RunEvent::ApprovalRequired {
                checkpoint_id,
                tool_name,
                capability,
                summary,
                diff_preview,
            } => {
                paused_step = Some(PausedWorkflowStep {
                    qualified_id: qualified_id.to_string(),
                    step_id: step_id.to_string(),
                    member_id: member_id.to_string(),
                    child_checkpoint_id: checkpoint_id.clone(),
                    tool_name: tool_name.clone(),
                    capability: *capability,
                    summary: summary.clone(),
                    diff_preview: diff_preview.clone(),
                });
            }
            _ => {}
        }
        if let Some(sender) = tx {
            let _ = sender
                .send(Ok(RunEvent::SubAgentEvent {
                    parent_run_id: parent_run_id.to_string(),
                    child_agent_id: member_id.to_string(),
                    event: Box::new(evt),
                }))
                .await;
        }
    }
    if let Some(out) = final_out {
        return Ok(MemberStepOutcome::Completed(out));
    }
    if let Some(p) = paused_step {
        return Ok(MemberStepOutcome::Paused(p));
    }
    Err(RagoError::Internal(format!(
        "workflow step '{step_id}' completed without RunOutput"
    )))
}

#[allow(clippy::too_many_arguments)]
async fn run_member_step_with_policy(
    parent_run_id: &str,
    qualified_id: &str,
    step_id: &str,
    member: &Arc<dyn Member>,
    step_ctx: RunContext,
    msg: String,
    tx: Option<&mpsc::Sender<Result<RunEvent, RagoError>>>,
    policy: StepPolicy,
) -> Result<MemberStepOutcome, RagoError> {
    let mut attempt = 0u32;
    loop {
        let exec_fut = async {
            let stream = member
                .run_stream(step_ctx.clone(), RunInput::new(msg.clone()))
                .await?;
            collect_workflow_member_stream(
                parent_run_id,
                qualified_id,
                step_id,
                member.id(),
                stream,
                tx,
            )
            .await
        };
        let res = if let Some(limit) = policy.timeout {
            match tokio::time::timeout(limit, exec_fut).await {
                Ok(r) => r,
                Err(_) => Err(RagoError::ToolTimeout {
                    tool: format!("workflow_step:{step_id}"),
                    timeout_secs: limit.as_secs(),
                }),
            }
        } else {
            exec_fut.await
        };

        match res {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if attempt >= policy.max_retries || matches!(err, RagoError::Cancelled) {
                    return Err(err);
                }
                attempt += 1;
                let delay = policy.backoff_ms.saturating_mul(1u64 << attempt.min(5));
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
            }
        }
    }
}

fn enqueue_paused_step<S>(state: &mut WorkflowState<S>, paused: PausedWorkflowStep) {
    if state
        .paused_step
        .as_ref()
        .is_some_and(|p| p.qualified_id == paused.qualified_id)
        || state
            .pending_paused_steps
            .iter()
            .any(|p| p.qualified_id == paused.qualified_id)
    {
        return;
    }
    if state.paused_step.is_none() {
        state.paused_step = Some(paused);
    } else {
        state.pending_paused_steps.push(paused);
    }
}

fn apply_member_output<S>(
    state: &mut WorkflowState<S>,
    step_id: &str,
    qualified_id: &str,
    out: RunOutput,
) {
    if let Some(child_taint) = out
        .metadata
        .get("rago.taint")
        .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
    {
        state.taint = state.taint.max(child_taint);
    }
    if let Some(raw_dc) = out
        .metadata
        .get("rago.data_classification")
        .and_then(|v| v.as_u64())
        .and_then(|n| u8::try_from(n).ok())
        .and_then(|n| DataClassification::try_from(n).ok())
    {
        state.data_classification = state.data_classification.max(raw_dc);
    }
    state.total_usage.add_assign(out.usage);
    state.step_outputs.insert(step_id.to_string(), out.text);
    state.completed_steps.insert(qualified_id.to_string());
}

fn merge_branch_into<S>(
    merged: &mut WorkflowState<S>,
    step_outputs: BTreeMap<String, String>,
    completed_steps: BTreeSet<String>,
    taint: TaintLevel,
    data_classification: DataClassification,
    base_usage: TokenUsage,
    branch_usage: TokenUsage,
) {
    for (k, v) in step_outputs {
        merged.step_outputs.insert(k, v);
    }
    for c in completed_steps {
        merged.completed_steps.insert(c);
    }
    merged.taint = merged.taint.max(taint);
    merged.data_classification = merged.data_classification.max(data_classification);
    let delta_prompt = branch_usage
        .prompt_tokens
        .saturating_sub(base_usage.prompt_tokens);
    let delta_comp = branch_usage
        .completion_tokens
        .saturating_sub(base_usage.completion_tokens);
    let delta_total = branch_usage
        .total_tokens
        .saturating_sub(base_usage.total_tokens);
    merged.total_usage.add_assign(TokenUsage {
        prompt_tokens: delta_prompt,
        completion_tokens: delta_comp,
        total_tokens: delta_total,
    });
}

/// Deterministic JSON-object diff merge for `Step::Parallel` (#40):
/// preserves every field added or modified by each parallel branch relative to `base_data`.
fn merge_json_object_data<S>(base_data: &S, branches: &[S]) -> Option<S>
where
    S: Serialize + DeserializeOwned,
{
    let base_val = serde_json::to_value(base_data).ok()?;
    let serde_json::Value::Object(base_map) = base_val else {
        return None;
    };
    let mut merged_map = base_map.clone();
    let mut modified_keys: HashSet<String> = HashSet::new();

    for branch in branches {
        let Ok(serde_json::Value::Object(bmap)) = serde_json::to_value(branch) else {
            continue;
        };
        for (k, v) in bmap {
            let changed = base_map.get(&k) != Some(&v);
            if changed {
                if !modified_keys.insert(k.clone()) && merged_map.get(&k) != Some(&v) {
                    tracing::warn!(
                        key = %k,
                        "Step::Parallel branches modified the same data key with different values; consider Step::ParallelMerge"
                    );
                }
                merged_map.insert(k, v);
            }
        }
    }

    serde_json::from_value(serde_json::Value::Object(merged_map)).ok()
}

/// Declarative YAML/JSON node format for `WorkflowFactory::from_spec`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SpecNode {
    Agent {
        id: String,
        member_id: String,
        prompt: String,
    },
    Team {
        id: String,
        member_id: String,
        prompt: String,
    },
    Sequence {
        id: String,
        steps: Vec<SpecNode>,
    },
    Parallel {
        id: String,
        steps: Vec<SpecNode>,
    },
    /// Conditional branching in declarative YAML/JSON workflows (#41).
    Condition {
        id: String,
        /// Step ID whose output is inspected (or if omitted, checks any completed output).
        step_id: Option<String>,
        /// Optional substring check.
        contains: Option<String>,
        /// Optional exact trimmed equality check.
        equals: Option<String>,
        then_branch: Box<SpecNode>,
        else_branch: Option<Box<SpecNode>>,
    },
    Loop {
        id: String,
        max_iters: usize,
        until_contains: Option<String>,
        body: Box<SpecNode>,
    },
}

/// Builds a `Workflow<serde_json::Value>` declaratively from a `WorkflowSpec` (YAML/JSON/DB).
pub struct WorkflowFactory;

impl WorkflowFactory {
    pub fn from_spec(
        spec: &WorkflowSpec,
        members: &HashMap<String, Arc<dyn Member>>,
    ) -> Result<Workflow<serde_json::Value>, RagoError> {
        let root_node: SpecNode = serde_json::from_value(spec.definition.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid WorkflowSpec definition: {e}")))?;
        let root = build_step_from_node(root_node, members)?;
        Workflow::try_new(&spec.id, &spec.name, root)
    }
}

fn build_step_from_node(
    node: SpecNode,
    members: &HashMap<String, Arc<dyn Member>>,
) -> Result<Step<serde_json::Value>, RagoError> {
    match node {
        SpecNode::Agent {
            id,
            member_id,
            prompt,
        } => {
            let member = members.get(&member_id).cloned().ok_or_else(|| {
                RagoError::InvalidSpec(format!("workflow references unknown member '{member_id}'"))
            })?;
            Ok(Step::Agent {
                id,
                member,
                prompt: Arc::new(move |state| render_prompt_template(&prompt, state)),
            })
        }
        SpecNode::Team {
            id,
            member_id,
            prompt,
        } => {
            let member = members.get(&member_id).cloned().ok_or_else(|| {
                RagoError::InvalidSpec(format!("workflow references unknown team '{member_id}'"))
            })?;
            Ok(Step::Team {
                id,
                member,
                prompt: Arc::new(move |state| render_prompt_template(&prompt, state)),
            })
        }
        SpecNode::Sequence { id, steps } => {
            let mut built = Vec::with_capacity(steps.len());
            for s in steps {
                built.push(build_step_from_node(s, members)?);
            }
            Ok(Step::Sequence { id, steps: built })
        }
        SpecNode::Parallel { id, steps } => {
            let mut built = Vec::with_capacity(steps.len());
            for s in steps {
                built.push(build_step_from_node(s, members)?);
            }
            Ok(Step::Parallel { id, steps: built })
        }
        SpecNode::Condition {
            id,
            step_id,
            contains,
            equals,
            then_branch,
            else_branch,
        } => {
            let then_step = Box::new(build_step_from_node(*then_branch, members)?);
            let else_step = match else_branch {
                Some(eb) => Some(Box::new(build_step_from_node(*eb, members)?)),
                None => None,
            };
            let predicate: StatePredicate<serde_json::Value> = Arc::new(move |st| {
                let target_text = if let Some(ref sid) = step_id {
                    st.step_outputs.get(sid).cloned().unwrap_or_default()
                } else {
                    st.step_outputs
                        .values()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                if let Some(ref eq) = equals {
                    return target_text.trim() == eq.trim();
                }
                if let Some(ref sub) = contains {
                    return target_text.contains(sub);
                }
                !target_text.trim().is_empty()
            });
            Ok(Step::Condition {
                id,
                predicate,
                then_branch: then_step,
                else_branch: else_step,
            })
        }
        SpecNode::Loop {
            id,
            max_iters,
            until_contains,
            body,
        } => {
            let built_body = build_step_from_node(*body, members)?;
            // #41: Scope `until_contains` strictly to outputs produced by the loop body's own steps
            // so earlier steps' outputs NEVER cause the loop to skip execution!
            let mut body_ids = Vec::new();
            built_body.collect_step_ids(&mut body_ids);
            let predicate: StatePredicate<serde_json::Value> = match until_contains {
                Some(needle) => Arc::new(move |st: &WorkflowState<serde_json::Value>| {
                    body_ids
                        .iter()
                        .filter_map(|bid| st.step_outputs.get(bid))
                        .any(|v| v.contains(&needle))
                }),
                None => Arc::new(|_| false),
            };
            Ok(Step::Loop {
                id,
                body: Box::new(built_body),
                until: predicate,
                max_iters,
            })
        }
    }
}

fn render_prompt_template(template: &str, state: &WorkflowState<serde_json::Value>) -> String {
    let mut rendered = template.to_string();
    for (k, v) in &state.step_outputs {
        rendered = rendered.replace(&format!("{{{{{k}}}}}"), v);
    }
    if let Some(input_str) = state.data.as_str() {
        rendered = rendered.replace("{{input}}", input_str);
    } else if let Some(obj) = state.data.as_object() {
        for (k, v) in obj {
            let val_str = v
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| v.to_string());
            rendered = rendered.replace(&format!("{{{{{k}}}}}"), &val_str);
        }
    }
    rendered
}
