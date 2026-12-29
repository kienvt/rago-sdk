use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::Arc;

use chrono::Utc;
use futures::Future;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    Member, Message, RagoError, RunCheckpoint, RunContext, RunEvent, RunInput, RunOutput, Storage,
    TokenUsage,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

pub const DEFAULT_MAX_GRAPH_STEPS: usize = 32;

/// Target returned by a static edge or dynamic conditional router in `StateGraph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphTarget {
    Node(String),
    End,
}

impl GraphTarget {
    pub fn node(id: impl Into<String>) -> Self {
        Self::Node(id.into())
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Node(id) => id.as_str(),
            Self::End => "__end__",
        }
    }
}

/// Trace record of a single node execution and routing decision in `StateGraph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphTraceEntry {
    pub step: usize,
    pub node_id: String,
    pub next_target: String,
}

/// Strongly typed state carried across cyclic `StateGraph` transitions and durable checkpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphState<S> {
    pub data: S,
    #[serde(default)]
    pub node_outputs: BTreeMap<String, String>,
    #[serde(default)]
    pub trace: Vec<GraphTraceEntry>,
    #[serde(default)]
    pub total_usage: TokenUsage,
    #[serde(default)]
    pub step_count: usize,
}

impl<S> GraphState<S> {
    pub fn new(data: S) -> Self {
        Self {
            data,
            node_outputs: BTreeMap::new(),
            trace: Vec::new(),
            total_usage: TokenUsage::default(),
            step_count: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GraphCheckpointPayload<S> {
    state: GraphState<S>,
    next_node: Option<String>,
}

pub type GraphPromptBuilder<S> = Arc<dyn Fn(&GraphState<S>) -> String + Send + Sync>;
pub type GraphStateUpdater<S> = Arc<dyn Fn(&mut S, &str) + Send + Sync>;
pub type GraphRouter<S> = Arc<dyn Fn(&GraphState<S>) -> GraphTarget + Send + Sync>;
pub type AsyncGraphFn<S> = Arc<
    dyn Fn(GraphState<S>) -> Pin<Box<dyn Future<Output = Result<GraphState<S>, RagoError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
enum GraphNode<S> {
    Member {
        id: String,
        member: Arc<dyn Member>,
        prompt: GraphPromptBuilder<S>,
        updater: Option<GraphStateUpdater<S>>,
    },
    Fn {
        func: AsyncGraphFn<S>,
    },
}

#[derive(Clone)]
enum GraphEdge<S> {
    Static(GraphTarget),
    Conditional(GraphRouter<S>),
}

/// Builder for a LangGraph-style cyclic, conditional `StateGraph<S>` supporting arbitrary
/// feedback loops, per-step durable checkpointing, live event streaming, and time-travel forking.
pub struct StateGraphBuilder<S> {
    id: String,
    name: String,
    entry_node: Option<String>,
    nodes: HashMap<String, GraphNode<S>>,
    edges: HashMap<String, GraphEdge<S>>,
    max_steps: usize,
    storage: Option<Arc<dyn Storage>>,
}

impl<S> StateGraphBuilder<S>
where
    S: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            entry_node: None,
            nodes: HashMap::new(),
            edges: HashMap::new(),
            max_steps: DEFAULT_MAX_GRAPH_STEPS,
            storage: None,
        }
    }

    pub fn add_member_node(
        mut self,
        id: impl Into<String>,
        member: Arc<dyn Member>,
        prompt: GraphPromptBuilder<S>,
        updater: Option<GraphStateUpdater<S>>,
    ) -> Self {
        let node_id = id.into();
        self.nodes.insert(
            node_id.clone(),
            GraphNode::Member {
                id: node_id,
                member,
                prompt,
                updater,
            },
        );
        self
    }

    pub fn add_fn_node(mut self, id: impl Into<String>, func: AsyncGraphFn<S>) -> Self {
        let node_id = id.into();
        self.nodes.insert(node_id, GraphNode::Fn { func });
        self
    }

    pub fn set_entry_point(mut self, node_id: impl Into<String>) -> Self {
        self.entry_node = Some(node_id.into());
        self
    }

    pub fn add_edge(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.edges
            .insert(from.into(), GraphEdge::Static(GraphTarget::Node(to.into())));
        self
    }

    pub fn add_edge_to_end(mut self, from: impl Into<String>) -> Self {
        self.edges
            .insert(from.into(), GraphEdge::Static(GraphTarget::End));
        self
    }

    pub fn add_conditional_edges(
        mut self,
        from: impl Into<String>,
        router: GraphRouter<S>,
    ) -> Self {
        self.edges
            .insert(from.into(), GraphEdge::Conditional(router));
        self
    }

    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps.max(1);
        self
    }

    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Validates graph topology (entry point, edge endpoints) and compiles an immutable `CompiledGraph<S>`.
    pub fn compile(self) -> Result<CompiledGraph<S>, RagoError> {
        let entry_node = self.entry_node.ok_or_else(|| {
            RagoError::InvalidSpec(format!("StateGraph '{}' has no entry point", self.id))
        })?;
        if !self.nodes.contains_key(&entry_node) {
            return Err(RagoError::InvalidSpec(format!(
                "StateGraph '{}' entry point '{entry_node}' is not a registered node",
                self.id
            )));
        }

        for (from, edge) in &self.edges {
            if !self.nodes.contains_key(from) {
                return Err(RagoError::InvalidSpec(format!(
                    "StateGraph '{}' edge source '{from}' is not a registered node",
                    self.id
                )));
            }
            if let GraphEdge::Static(GraphTarget::Node(target)) = edge
                && !self.nodes.contains_key(target)
            {
                return Err(RagoError::InvalidSpec(format!(
                    "StateGraph '{}' static edge '{from} -> {target}' points to unknown node",
                    self.id
                )));
            }
        }

        Ok(CompiledGraph {
            id: self.id,
            name: self.name,
            entry_node,
            nodes: self.nodes,
            edges: self.edges,
            max_steps: self.max_steps,
            storage: self.storage,
        })
    }
}

/// Compiled cyclic `StateGraph<S>` engine with per-step durable checkpoints, resume,
/// time-travel state forking, and live `RunEvent` streaming.
#[derive(Clone)]
pub struct CompiledGraph<S> {
    pub id: String,
    pub name: String,
    entry_node: String,
    nodes: HashMap<String, GraphNode<S>>,
    edges: HashMap<String, GraphEdge<S>>,
    max_steps: usize,
    storage: Option<Arc<dyn Storage>>,
}

impl<S> CompiledGraph<S>
where
    S: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    pub fn checkpoint_id_for_run(&self, run_id: &str) -> String {
        format!("sg_{}_{}", self.id, run_id)
    }

    /// Executes the graph from its entry node until reaching `GraphTarget::End`.
    pub async fn run(&self, ctx: &RunContext, initial_data: S) -> Result<GraphState<S>, RagoError> {
        let state = GraphState::new(initial_data);
        self.execute_loop(ctx, state, Some(self.entry_node.clone()), None)
            .await
    }

    /// Executes the graph while streaming unified `RunEvent`s (including forwarded `SubAgentEvent`s).
    pub async fn run_stream(
        &self,
        ctx: RunContext,
        initial_data: S,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let graph = self.clone();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let _ = tx
                .send(Ok(RunEvent::RunStarted {
                    run_id: ctx.run_id.clone(),
                    session_id: ctx.session_id.clone(),
                    agent_id: graph.id.clone(),
                }))
                .await;

            let initial = GraphState::new(initial_data);
            match graph
                .execute_loop(&ctx, initial, Some(graph.entry_node.clone()), Some(&tx))
                .await
            {
                Ok(final_state) => {
                    let final_text = final_state
                        .trace
                        .last()
                        .and_then(|t| final_state.node_outputs.get(&t.node_id))
                        .cloned()
                        .unwrap_or_default();
                    let mut metadata = BTreeMap::new();
                    metadata.insert(
                        "rago.graph.trace".to_string(),
                        json!(
                            final_state
                                .trace
                                .iter()
                                .map(|t| t.node_id.clone())
                                .collect::<Vec<_>>()
                        ),
                    );
                    if let Ok(state_val) = serde_json::to_value(&final_state.data) {
                        metadata.insert("rago.graph.state".to_string(), state_val);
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
                                text: final_text.clone(),
                                usage: final_state.total_usage,
                                turns: u32::try_from(final_state.step_count).unwrap_or(u32::MAX),
                                messages: vec![Message::assistant(final_text)],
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

    /// Resumes an interrupted or paused graph execution from its last saved checkpoint in `Storage`.
    pub async fn resume(
        &self,
        checkpoint_id: &str,
        ctx: &RunContext,
    ) -> Result<GraphState<S>, RagoError> {
        let payload = self.load_payload(checkpoint_id).await?;
        self.execute_loop(ctx, payload.state, payload.next_node, None)
            .await
    }

    /// Time-Travel / State Forking: loads an existing checkpoint without mutating it, applies a
    /// caller-supplied `patch` to `GraphState<S>` and/or `next_node`, and continues execution under
    /// `new_ctx`'s own checkpoint ID.
    pub async fn fork_from_checkpoint<F>(
        &self,
        source_checkpoint_id: &str,
        new_ctx: &RunContext,
        patch: F,
    ) -> Result<GraphState<S>, RagoError>
    where
        F: FnOnce(&mut GraphState<S>, &mut Option<String>),
    {
        let mut payload = self.load_payload(source_checkpoint_id).await?;
        patch(&mut payload.state, &mut payload.next_node);
        self.persist_payload(new_ctx, &payload).await?;
        self.execute_loop(new_ctx, payload.state, payload.next_node, None)
            .await
    }

    async fn load_payload(
        &self,
        checkpoint_id: &str,
    ) -> Result<GraphCheckpointPayload<S>, RagoError> {
        let storage = self.storage.as_ref().ok_or_else(|| {
            RagoError::Storage(
                "cannot load graph checkpoint without configured Storage".to_string(),
            )
        })?;
        let cp = storage
            .load_checkpoint(checkpoint_id)
            .await?
            .ok_or_else(|| {
                RagoError::Storage(format!("graph checkpoint '{checkpoint_id}' not found"))
            })?;
        Ok(serde_json::from_value(cp.state_json)?)
    }

    async fn persist_payload(
        &self,
        ctx: &RunContext,
        payload: &GraphCheckpointPayload<S>,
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
            state_json: serde_json::to_value(payload)?,
            taint: ctx.taint,
            data_classification: ctx.data_classification,
            created_at: Utc::now(),
        };
        store.save_checkpoint(&cp).await
    }

    async fn execute_loop(
        &self,
        ctx: &RunContext,
        mut state: GraphState<S>,
        mut current: Option<String>,
        tx: Option<&mpsc::Sender<Result<RunEvent, RagoError>>>,
    ) -> Result<GraphState<S>, RagoError> {
        while let Some(node_id) = current {
            if ctx.cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }
            if state.step_count >= self.max_steps {
                return Err(RagoError::BudgetExceeded(format!(
                    "StateGraph '{}' exceeded max_steps ({})",
                    self.id, self.max_steps
                )));
            }

            let node = self.nodes.get(&node_id).ok_or_else(|| {
                RagoError::InvalidSpec(format!(
                    "StateGraph '{}' routed to unknown node '{node_id}'",
                    self.id
                ))
            })?;

            match node {
                GraphNode::Member {
                    id,
                    member,
                    prompt,
                    updater,
                } => {
                    let msg = prompt(&state);
                    let out = if let Some(sender) = tx {
                        let mut stream = member.run_stream(ctx.clone(), RunInput::new(msg)).await?;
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
                                "graph member node '{id}' completed without RunOutput"
                            ))
                        })?
                    } else {
                        member.run(ctx.clone(), RunInput::new(msg)).await?
                    };

                    state.total_usage.add_assign(out.usage);
                    state.node_outputs.insert(id.clone(), out.text.clone());
                    if let Some(upd) = updater {
                        upd(&mut state.data, &out.text);
                    }
                }
                GraphNode::Fn { func, .. } => {
                    state = func(state).await?;
                }
            }

            state.step_count += 1;

            let target = match self.edges.get(&node_id) {
                Some(GraphEdge::Static(t)) => t.clone(),
                Some(GraphEdge::Conditional(router)) => router(&state),
                None => GraphTarget::End,
            };

            state.trace.push(GraphTraceEntry {
                step: state.step_count,
                node_id: node_id.clone(),
                next_target: target.label().to_string(),
            });

            current = match target {
                GraphTarget::Node(next) => {
                    if !self.nodes.contains_key(&next) {
                        return Err(RagoError::InvalidSpec(format!(
                            "StateGraph '{}' conditional router returned unknown node '{next}'",
                            self.id
                        )));
                    }
                    Some(next)
                }
                GraphTarget::End => None,
            };

            let payload = GraphCheckpointPayload {
                state: state.clone(),
                next_node: current.clone(),
            };
            self.persist_payload(ctx, &payload).await?;
        }

        Ok(state)
    }
}
