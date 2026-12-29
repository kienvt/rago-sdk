use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use futures::Future;
use futures::future::join_all;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    DataClassification, Member, Message, RagoError, RunCheckpoint, RunContext, RunEvent, RunInput,
    RunOutput, Storage, TaintLevel, TokenUsage, WorkflowSpec,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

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
}

/// Deterministic Workflow Engine with per-step durable checkpointing to `Storage`.
#[derive(Clone)]
pub struct Workflow<S> {
    pub id: String,
    pub name: String,
    pub root: Step<S>,
    storage: Option<Arc<dyn Storage>>,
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
        }
    }

    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Runs the workflow from the beginning, saving a durable checkpoint after each completed step.
    pub async fn run(
        &self,
        ctx: &RunContext,
        initial_data: S,
    ) -> Result<WorkflowState<S>, RagoError> {
        let state = WorkflowState::new(initial_data);
        self.execute_step(&self.root, ctx, state, "", None).await
    }

    /// Runs the workflow while streaming unified `RunEvent`s (including forwarded `SubAgentEvent`s
    /// from inner `Agent` and `Team` steps) for live TUI/SSE consumption.
    pub async fn run_stream(
        &self,
        ctx: RunContext,
        initial_data: S,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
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
                .execute_step(&wf.root, &ctx, initial, "", Some(tx.clone()))
                .await
            {
                Ok(final_state) => {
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
                                turns: u32::try_from(final_state.completed_steps.len())
                                    .unwrap_or(u32::MAX),
                                messages: vec![Message::assistant(summary)],
                                metadata,
                            },
                        }))
                        .await;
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

    /// Resumes an interrupted or paused workflow run from its last saved per-step checkpoint in `Storage`.
    /// Steps already recorded in `completed_steps` are skipped deterministically.
    pub async fn resume(
        &self,
        checkpoint_id: &str,
        ctx: &RunContext,
    ) -> Result<WorkflowState<S>, RagoError> {
        let storage = self.storage.as_ref().ok_or_else(|| {
            RagoError::Storage("cannot resume workflow without configured Storage".to_string())
        })?;
        let cp = storage
            .load_checkpoint(checkpoint_id)
            .await?
            .ok_or_else(|| {
                RagoError::Storage(format!("workflow checkpoint '{checkpoint_id}' not found"))
            })?;
        let state: WorkflowState<S> = serde_json::from_value(cp.state_json)?;
        self.execute_step(&self.root, ctx, state, "", None).await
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
            taint: ctx.taint,
            data_classification: ctx.data_classification,
            created_at: Utc::now(),
        };
        store.save_checkpoint(&cp).await
    }

    fn execute_step<'a>(
        &'a self,
        step: &'a Step<S>,
        ctx: &'a RunContext,
        mut state: WorkflowState<S>,
        scope_prefix: &'a str,
        tx: Option<mpsc::Sender<Result<RunEvent, RagoError>>>,
    ) -> Pin<Box<dyn Future<Output = Result<WorkflowState<S>, RagoError>> + Send + 'a>> {
        Box::pin(async move {
            if ctx.cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }

            let qualified_id = if scope_prefix.is_empty() {
                step.id().to_string()
            } else {
                format!("{scope_prefix}/{}", step.id())
            };

            if state.completed_steps.contains(&qualified_id) {
                return Ok(state);
            }

            match step {
                Step::Agent { id, member, prompt } | Step::Team { id, member, prompt } => {
                    let msg = prompt(&state);
                    let mut step_ctx = ctx.clone();
                    step_ctx.elevate_taint(state.taint);
                    step_ctx.elevate_data_classification(state.data_classification);
                    let out = if let Some(ref sender) = tx {
                        let mut stream = member.run_stream(step_ctx, RunInput::new(msg)).await?;
                        let mut final_out = None;
                        while let Some(evt_res) = stream.next().await {
                            let evt = evt_res?;
                            if let RunEvent::RunCompleted { ref output } = evt {
                                final_out = Some(output.clone());
                            }
                            let _ = sender
                                .send(Ok(RunEvent::SubAgentEvent {
                                    parent_run_id: ctx.run_id.clone(),
                                    child_agent_id: member.id().to_string(),
                                    event: Box::new(evt),
                                }))
                                .await;
                        }
                        final_out.ok_or_else(|| {
                            RagoError::Internal(format!(
                                "workflow step '{id}' completed without RunOutput"
                            ))
                        })?
                    } else {
                        member.run(step_ctx, RunInput::new(msg)).await?
                    };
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
                    state.step_outputs.insert(id.clone(), out.text);
                    state.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &state).await?;
                    Ok(state)
                }
                Step::Fn { func, .. } => {
                    state = func(state).await?;
                    state.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &state).await?;
                    Ok(state)
                }
                Step::Sequence { steps, .. } => {
                    for sub in steps {
                        state = self
                            .execute_step(sub, ctx, state, &qualified_id, tx.clone())
                            .await?;
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &state).await?;
                    Ok(state)
                }
                Step::Parallel { steps, .. } => {
                    let futs = steps.iter().map(|sub| {
                        let branch_state = state.clone();
                        let q = qualified_id.clone();
                        let tx_c = tx.clone();
                        async move { self.execute_step(sub, ctx, branch_state, &q, tx_c).await }
                    });
                    let branch_results = join_all(futs).await;

                    let base_usage = state.total_usage;
                    let mut merged = state;
                    for res in branch_results {
                        let b = res?;
                        for (k, v) in b.step_outputs {
                            merged.step_outputs.insert(k, v);
                        }
                        for c in b.completed_steps {
                            merged.completed_steps.insert(c);
                        }
                        merged.taint = merged.taint.max(b.taint);
                        merged.data_classification =
                            merged.data_classification.max(b.data_classification);
                        // Add only each branch's delta usage on top of base.
                        let delta_prompt = b
                            .total_usage
                            .prompt_tokens
                            .saturating_sub(base_usage.prompt_tokens);
                        let delta_comp = b
                            .total_usage
                            .completion_tokens
                            .saturating_sub(base_usage.completion_tokens);
                        let delta_total = b
                            .total_usage
                            .total_tokens
                            .saturating_sub(base_usage.total_tokens);
                        merged.total_usage.add_assign(TokenUsage {
                            prompt_tokens: delta_prompt,
                            completion_tokens: delta_comp,
                            total_tokens: delta_total,
                        });
                    }
                    merged.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &merged).await?;
                    Ok(merged)
                }
                Step::ParallelMerge { steps, merger, .. } => {
                    let futs = steps.iter().map(|sub| {
                        let branch_state = state.clone();
                        let q = qualified_id.clone();
                        let tx_c = tx.clone();
                        async move { self.execute_step(sub, ctx, branch_state, &q, tx_c).await }
                    });
                    let branch_results = join_all(futs).await;

                    let base_usage = state.total_usage;
                    let base_data = state.data.clone();
                    let mut merged = state;
                    let mut branch_datas = Vec::with_capacity(branch_results.len());
                    for res in branch_results {
                        let b = res?;
                        branch_datas.push(b.data);
                        for (k, v) in b.step_outputs {
                            merged.step_outputs.insert(k, v);
                        }
                        for c in b.completed_steps {
                            merged.completed_steps.insert(c);
                        }
                        merged.taint = merged.taint.max(b.taint);
                        merged.data_classification =
                            merged.data_classification.max(b.data_classification);
                        let delta_prompt = b
                            .total_usage
                            .prompt_tokens
                            .saturating_sub(base_usage.prompt_tokens);
                        let delta_comp = b
                            .total_usage
                            .completion_tokens
                            .saturating_sub(base_usage.completion_tokens);
                        let delta_total = b
                            .total_usage
                            .total_tokens
                            .saturating_sub(base_usage.total_tokens);
                        merged.total_usage.add_assign(TokenUsage {
                            prompt_tokens: delta_prompt,
                            completion_tokens: delta_comp,
                            total_tokens: delta_total,
                        });
                    }
                    merged.data = merger(&base_data, &branch_datas);
                    merged.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &merged).await?;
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
                            .execute_step(then_branch, ctx, state, &qualified_id, tx.clone())
                            .await?;
                    } else if let Some(eb) = else_branch {
                        state = self
                            .execute_step(eb, ctx, state, &qualified_id, tx.clone())
                            .await?;
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &state).await?;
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
                            .execute_step(body, ctx, state, &iter_scope, tx.clone())
                            .await?;
                        if until(&state) {
                            break;
                        }
                    }
                    state.completed_steps.insert(qualified_id);
                    self.persist_checkpoint(ctx, &state).await?;
                    Ok(state)
                }
            }
        })
    }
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
        members: &std::collections::HashMap<String, Arc<dyn Member>>,
    ) -> Result<Workflow<serde_json::Value>, RagoError> {
        let root_node: SpecNode = serde_json::from_value(spec.definition.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid WorkflowSpec definition: {e}")))?;
        let root = build_step_from_node(root_node, members)?;
        Ok(Workflow::new(&spec.id, &spec.name, root))
    }
}

fn build_step_from_node(
    node: SpecNode,
    members: &std::collections::HashMap<String, Arc<dyn Member>>,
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
        SpecNode::Loop {
            id,
            max_iters,
            until_contains,
            body,
        } => {
            let built_body = build_step_from_node(*body, members)?;
            let predicate: StatePredicate<serde_json::Value> = match until_contains {
                Some(needle) => Arc::new(move |state: &WorkflowState<serde_json::Value>| {
                    state.step_outputs.values().any(|v| v.contains(&needle))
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
    rendered
}
