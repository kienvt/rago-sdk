use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    BudgetSpec, Member, Message, RagoError, RunCheckpoint, RunContext, RunEvent, RunInput,
    RunOutput, Storage, TaintLevel, TokenUsage, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, BudgetTracker};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;

use crate::context::{
    ContextMode, DEFAULT_MAX_NESTING_DEPTH, build_child_input, derive_child_context,
    derive_child_context_with_options,
};

/// Security and context inheritance policy applied whenever an LLM dynamically delegates or hands off.
#[derive(Debug, Clone)]
pub struct DelegationPolicy {
    pub allowed_capabilities: Option<BTreeSet<ToolCapability>>,
    pub max_nesting_depth: u32,
    pub context_mode: ContextMode,
}

impl Default for DelegationPolicy {
    fn default() -> Self {
        Self {
            allowed_capabilities: None,
            max_nesting_depth: DEFAULT_MAX_NESTING_DEPTH,
            context_mode: ContextMode::Isolated,
        }
    }
}

/// Audit record captured for every LLM-driven dynamic delegation call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationRecord {
    pub member_id: String,
    pub task_brief: String,
    pub output_text: String,
    pub usage: TokenUsage,
    pub turns: u32,
}

/// Tool allowing a Leader/Supervisor Agent to dynamically choose which sub-agent (or nested Team)
/// to invoke, with a custom task brief, across multiple reflection/iteration rounds.
///
/// Every call strictly enforces Rago's Multi-Agent security invariants via `derive_child_context`:
/// - Least-Privilege (`parent ∩ team ∩ member`)
/// - Live remaining `BudgetTracker` inheritance & deduction
/// - Monotonic `TaintLevel` & `DataClassification`
/// - `max_nesting_depth` anti-recursion guard
#[derive(Clone)]
pub struct DelegateToMemberTool {
    tool_name: String,
    members: HashMap<String, Arc<dyn Member>>,
    member_order: Vec<String>,
    budget_spec: BudgetSpec,
    per_run_budgets: Arc<RwLock<HashMap<String, Arc<BudgetTracker>>>>,
    observer_budget: Option<Arc<BudgetTracker>>,
    policy: DelegationPolicy,
    trace: Arc<RwLock<Vec<DelegationRecord>>>,
    event_tx: Option<mpsc::Sender<Result<RunEvent, RagoError>>>,
}

impl DelegateToMemberTool {
    /// Creates a delegation tool whose budget limits are enforced **per `ctx.run_id`** (#34),
    /// initialized from `budget`'s configured limits so long-lived agents never permanently
    /// exhaust their delegation quota across separate runs, while mirroring usage telemetry
    /// back into `budget` for caller inspection.
    pub fn new(
        members: Vec<Arc<dyn Member>>,
        budget: Arc<BudgetTracker>,
    ) -> Result<Self, RagoError> {
        let snap = budget.snapshot();
        let spec = BudgetSpec {
            max_turns: snap.remaining_turns().max(1),
            max_tokens: snap.max_tokens.saturating_sub(snap.tokens_used),
            max_cost_usd: snap.remaining_cost_usd(),
            max_parallel_tools: 4,
            max_tool_calls: snap.remaining_tool_calls(),
        };
        let mut tool = Self::from_budget_spec(members, spec)?;
        tool.observer_budget = Some(budget);
        Ok(tool)
    }

    /// Creates a delegation tool with an explicit per-run `BudgetSpec` (#34).
    pub fn from_budget_spec(
        members: Vec<Arc<dyn Member>>,
        budget_spec: BudgetSpec,
    ) -> Result<Self, RagoError> {
        if members.is_empty() {
            return Err(RagoError::InvalidSpec(
                "DelegateToMemberTool requires at least one member".to_string(),
            ));
        }
        let mut map = HashMap::with_capacity(members.len());
        let mut order = Vec::with_capacity(members.len());
        for m in members {
            let id = m.id().to_string();
            if map.insert(id.clone(), m).is_some() {
                return Err(RagoError::InvalidSpec(format!(
                    "duplicate member id '{id}' in DelegateToMemberTool"
                )));
            }
            order.push(id);
        }
        Ok(Self {
            tool_name: "delegate_to_member".to_string(),
            members: map,
            member_order: order,
            budget_spec,
            per_run_budgets: Arc::new(RwLock::new(HashMap::new())),
            observer_budget: None,
            policy: DelegationPolicy::default(),
            trace: Arc::new(RwLock::new(Vec::new())),
            event_tx: None,
        })
    }

    async fn budget_for_run(&self, run_id: &str) -> Arc<BudgetTracker> {
        if let Some(existing) = self.per_run_budgets.read().await.get(run_id) {
            return Arc::clone(existing);
        }
        let mut guard = self.per_run_budgets.write().await;
        if guard.len() >= 1024 && !guard.contains_key(run_id) {
            guard.clear();
        }
        Arc::clone(
            guard
                .entry(run_id.to_string())
                .or_insert_with(|| Arc::new(BudgetTracker::from_spec(&self.budget_spec))),
        )
    }

    pub fn with_tool_name(mut self, name: impl Into<String>) -> Self {
        self.tool_name = name.into();
        self
    }

    pub fn with_policy(mut self, policy: DelegationPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_event_tx(mut self, tx: mpsc::Sender<Result<RunEvent, RagoError>>) -> Self {
        self.event_tx = Some(tx);
        self
    }

    pub fn trace_handle(&self) -> Arc<RwLock<Vec<DelegationRecord>>> {
        Arc::clone(&self.trace)
    }

    pub async fn records(&self) -> Vec<DelegationRecord> {
        self.trace.read().await.clone()
    }
}

#[async_trait]
impl Tool for DelegateToMemberTool {
    fn definition(&self) -> ToolDefinition {
        let roster_desc: Vec<String> = self
            .member_order
            .iter()
            .filter_map(|id| {
                self.members
                    .get(id)
                    .map(|m| format!("'{}' ({})", m.id(), m.name()))
            })
            .collect();

        ToolDefinition {
            name: self.tool_name.clone(),
            description: format!(
                "Delegate a focused subtask to a specialist team member and receive their report. Available members: {}.",
                roster_desc.join(", ")
            ),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "member_id": {
                        "type": "string",
                        "enum": self.member_order,
                        "description": "ID of the specialist member to delegate to."
                    },
                    "task_brief": {
                        "type": "string",
                        "description": "Clear, self-contained instructions and feedback for the member."
                    }
                },
                "required": ["member_id", "task_brief"],
                "additionalProperties": false
            }),
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    // #78: Multi-turn delegated sub-agents enforce their own per-tool timeouts and budgets,
    // so the parent Agent's default 60s tool timeout must NOT prematurely kill delegation!
    fn timeout_override(&self) -> Option<Option<std::time::Duration>> {
        Some(None)
    }

    #[tracing::instrument(skip_all, fields(tool = %self.tool_name, run_id = %ctx.run_id))]
    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let member_id = args
            .get("member_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: "missing required string field 'member_id'".to_string(),
            })?;
        let task_brief = args
            .get("task_brief")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: "missing required string field 'task_brief'".to_string(),
            })?;

        let member = self
            .members
            .get(member_id)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: format!("unknown delegation target member '{member_id}'"),
            })?;

        let run_budget = self.budget_for_run(&ctx.run_id).await;
        let child_ctx = derive_child_context_with_options(
            ctx,
            self.policy.allowed_capabilities.as_ref(),
            member.capabilities(),
            &run_budget,
            self.policy.max_nesting_depth,
            self.policy.context_mode,
            1,
        )?;

        let mut parent_input = RunInput::new(task_brief.to_string());
        if self.policy.context_mode == ContextMode::Shared
            && let Some(raw_hist) = ctx.metadata.get("rago.parent_history")
            && let Ok(hist) = serde_json::from_value::<Vec<Message>>(raw_hist.clone())
        {
            parent_input.history = hist;
        }
        let child_input = build_child_input(
            self.policy.context_mode,
            &parent_input,
            task_brief.to_string(),
        );

        let out = if let Some(tx) = &self.event_tx {
            match run_member_with_forwarding(&ctx.run_id, member, child_ctx, child_input, tx)
                .await?
            {
                ChildMemberOutcome::Completed(o) => o,
                ChildMemberOutcome::Paused(p) => {
                    return Err(RagoError::ApprovalRequired {
                        checkpoint_id: p.checkpoint_id,
                    });
                }
            }
        } else {
            member.run(child_ctx, child_input).await?
        };

        for _ in 0..out.turns.max(1) {
            run_budget.record_turn()?;
            if let Some(obs) = &self.observer_budget {
                let _ = obs.record_turn();
            }
        }
        let child_cost = extract_output_cost(&out);
        run_budget.record_usage(out.usage, child_cost)?;
        if let Some(obs) = &self.observer_budget {
            let _ = obs.record_usage(out.usage, child_cost);
        }

        self.trace.write().await.push(DelegationRecord {
            member_id: member_id.to_string(),
            task_brief: task_brief.to_string(),
            output_text: out.text.clone(),
            usage: out.usage,
            turns: out.turns,
        });

        let child_taint = out
            .metadata
            .get("rago.taint")
            .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
            .unwrap_or(TaintLevel::Trusted);
        let mut tool_out = ToolOutput::ok(out.text);
        tool_out.taint = ctx.taint.max(child_taint);
        if let Some(dc) = out.metadata.get("rago.data_classification") {
            tool_out
                .metadata
                .insert("max_data_classification".to_string(), dc.clone());
        }
        Ok(tool_out)
    }

    async fn resume_approval(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
        child_checkpoint_id: &str,
        decision: &str,
        feedback: Option<String>,
    ) -> Result<ToolOutput, RagoError> {
        let member_id = args
            .get("member_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: "missing string field 'member_id' on resume_approval".to_string(),
            })?;
        let task_brief = args
            .get("task_brief")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        let member = self
            .members
            .get(member_id)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: format!("unknown delegation target member '{member_id}'"),
            })?;

        let run_budget = self.budget_for_run(&ctx.run_id).await;
        let child_ctx = derive_child_context_with_options(
            ctx,
            self.policy.allowed_capabilities.as_ref(),
            member.capabilities(),
            &run_budget,
            self.policy.max_nesting_depth,
            self.policy.context_mode,
            1,
        )?;

        let stream = member
            .resume_approval_stream(child_ctx, child_checkpoint_id, decision, feedback)
            .await?;

        let outcome = if let Some(tx) = &self.event_tx {
            collect_forwarded_stream(&ctx.run_id, member_id, stream, tx).await?
        } else {
            let (dummy_tx, _dummy_rx) = mpsc::channel(64);
            collect_forwarded_stream(&ctx.run_id, member_id, stream, &dummy_tx).await?
        };

        let out = match outcome {
            ChildMemberOutcome::Completed(o) => o,
            ChildMemberOutcome::Paused(p) => {
                return Err(RagoError::ApprovalRequired {
                    checkpoint_id: p.checkpoint_id,
                });
            }
        };

        for _ in 0..out.turns.max(1) {
            run_budget.record_turn()?;
            if let Some(obs) = &self.observer_budget {
                let _ = obs.record_turn();
            }
        }
        let child_cost = extract_output_cost(&out);
        run_budget.record_usage(out.usage, child_cost)?;
        if let Some(obs) = &self.observer_budget {
            let _ = obs.record_usage(out.usage, child_cost);
        }

        self.trace.write().await.push(DelegationRecord {
            member_id: member_id.to_string(),
            task_brief: task_brief.to_string(),
            output_text: out.text.clone(),
            usage: out.usage,
            turns: out.turns,
        });

        let child_taint = out
            .metadata
            .get("rago.taint")
            .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
            .unwrap_or(TaintLevel::Trusted);
        let mut tool_out = ToolOutput::ok(out.text);
        tool_out.taint = ctx.taint.max(child_taint);
        if let Some(dc) = out.metadata.get("rago.data_classification") {
            tool_out
                .metadata
                .insert("max_data_classification".to_string(), dc.clone());
        }
        Ok(tool_out)
    }
}

/// Request emitted when an LLM decides to transfer conversation ownership to another Agent/Team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRequest {
    pub target_member_id: String,
    pub reason: String,
    pub handoff_message: Option<String>,
}

/// Metadata key carrying the owning `SwarmRunner` run ID so `HandoffTool` signals stay strictly
/// isolated per concurrent Swarm run (S11).
pub const SWARM_RUN_ID_KEY: &str = "rago.swarm.run_id";
const DEFAULT_HANDOFF_RUN_KEY: &str = "_default";

/// Per-run isolated signal mailbox connecting `HandoffTool` instances to a `SwarmRunner` (S11).
#[derive(Debug, Clone, Default)]
pub struct HandoffSignal {
    inner: Arc<RwLock<HashMap<String, HandoffRequest>>>,
}

impl HandoffSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set(&self, req: HandoffRequest) {
        self.set_for_run(DEFAULT_HANDOFF_RUN_KEY, req).await;
    }

    pub async fn set_for_run(&self, run_id: impl Into<String>, req: HandoffRequest) {
        self.inner.write().await.insert(run_id.into(), req);
    }

    pub async fn take(&self) -> Option<HandoffRequest> {
        self.take_for_run(DEFAULT_HANDOFF_RUN_KEY).await
    }

    pub async fn take_for_run(&self, run_id: &str) -> Option<HandoffRequest> {
        self.inner.write().await.remove(run_id)
    }

    pub async fn peek(&self) -> Option<HandoffRequest> {
        self.peek_for_run(DEFAULT_HANDOFF_RUN_KEY).await
    }

    pub async fn peek_for_run(&self, run_id: &str) -> Option<HandoffRequest> {
        self.inner.read().await.get(run_id).cloned()
    }

    pub async fn clear_run(&self, run_id: &str) {
        self.inner.write().await.remove(run_id);
    }
}

/// Execution mode for `HandoffTool`.
#[derive(Clone)]
pub enum HandoffMode {
    /// Immediately executes the target member with least-privilege context and returns its output.
    Inline,
    /// Signals a `SwarmRunner` to transfer active conversation control to the target member.
    Signal(HandoffSignal),
}

/// LLM-callable handoff tool (`transfer_to_<member_id>` or unified `transfer_to_member`).
/// Enables OpenAI Agents SDK / Swarm-style autonomous multi-hop agent transfers.
#[derive(Clone)]
pub struct HandoffTool {
    tool_name: String,
    description: String,
    fixed_target: Option<String>,
    members: HashMap<String, Arc<dyn Member>>,
    member_order: Vec<String>,
    budget: Arc<BudgetTracker>,
    policy: DelegationPolicy,
    mode: HandoffMode,
}

impl HandoffTool {
    /// Creates a dedicated handoff tool named `transfer_to_<member_id>` for a single target member.
    pub fn for_member(
        target: Arc<dyn Member>,
        budget: Arc<BudgetTracker>,
        mode: HandoffMode,
    ) -> Self {
        let id = target.id().to_string();
        let sanitized: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let tool_name = format!("transfer_to_{sanitized}");
        let description = format!(
            "Transfer the active conversation to specialist '{}' ({}) when their expertise is needed.",
            target.id(),
            target.name()
        );
        let mut map = HashMap::new();
        map.insert(id.clone(), target);
        Self {
            tool_name,
            description,
            fixed_target: Some(id.clone()),
            members: map,
            member_order: vec![id],
            budget,
            policy: DelegationPolicy::default(),
            mode,
        }
    }

    /// Creates a unified `transfer_to_member` tool allowing an LLM to hand off to any listed member.
    pub fn router(
        members: Vec<Arc<dyn Member>>,
        budget: Arc<BudgetTracker>,
        mode: HandoffMode,
    ) -> Result<Self, RagoError> {
        if members.is_empty() {
            return Err(RagoError::InvalidSpec(
                "HandoffTool::router requires at least one target member".to_string(),
            ));
        }
        let mut map = HashMap::with_capacity(members.len());
        let mut order = Vec::with_capacity(members.len());
        let mut labels = Vec::with_capacity(members.len());
        for m in members {
            let id = m.id().to_string();
            labels.push(format!("'{}' ({})", m.id(), m.name()));
            if map.insert(id.clone(), m).is_some() {
                return Err(RagoError::InvalidSpec(format!(
                    "duplicate member id '{id}' in HandoffTool::router"
                )));
            }
            order.push(id);
        }
        Ok(Self {
            tool_name: "transfer_to_member".to_string(),
            description: format!(
                "Transfer active ownership of the conversation to another specialist: {}.",
                labels.join(", ")
            ),
            fixed_target: None,
            members: map,
            member_order: order,
            budget,
            policy: DelegationPolicy::default(),
            mode,
        })
    }

    pub fn with_policy(mut self, policy: DelegationPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

#[async_trait]
impl Tool for HandoffTool {
    fn definition(&self) -> ToolDefinition {
        let parameters_schema = if self.fixed_target.is_some() {
            json!({
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Why the conversation is being transferred to this specialist."
                    },
                    "context_summary": {
                        "type": "string",
                        "description": "Concise summary of what has been resolved and what remains."
                    }
                },
                "required": ["reason"],
                "additionalProperties": false
            })
        } else {
            json!({
                "type": "object",
                "properties": {
                    "target_member_id": {
                        "type": "string",
                        "enum": self.member_order,
                        "description": "ID of the specialist to transfer to."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why the conversation is being transferred."
                    },
                    "context_summary": {
                        "type": "string",
                        "description": "Concise summary of progress so far and remaining request."
                    }
                },
                "required": ["target_member_id", "reason"],
                "additionalProperties": false
            })
        };

        ToolDefinition {
            name: self.tool_name.clone(),
            description: self.description.clone(),
            parameters_schema,
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    // #78: Multi-turn delegated sub-agents enforce their own per-tool timeouts and budgets,
    // so the parent Agent's default 60s tool timeout must NOT prematurely kill delegation!
    fn timeout_override(&self) -> Option<Option<std::time::Duration>> {
        Some(None)
    }

    #[tracing::instrument(skip_all, fields(tool = %self.tool_name, run_id = %ctx.run_id))]
    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let target_id = if let Some(fixed) = &self.fixed_target {
            fixed.as_str()
        } else {
            args.get("target_member_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| RagoError::ToolExecution {
                    tool: self.tool_name.clone(),
                    reason: "missing required string field 'target_member_id'".to_string(),
                })?
        };
        let reason = args
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("specialist handoff")
            .to_string();
        let context_summary = args
            .get("context_summary")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        let target = self
            .members
            .get(target_id)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: self.tool_name.clone(),
                reason: format!("unknown handoff target member '{target_id}'"),
            })?;

        match &self.mode {
            HandoffMode::Signal(signal) => {
                let run_key = ctx
                    .metadata
                    .get(SWARM_RUN_ID_KEY)
                    .and_then(|v| v.as_str())
                    .unwrap_or(&ctx.run_id);
                signal
                    .set_for_run(
                        run_key,
                        HandoffRequest {
                            target_member_id: target_id.to_string(),
                            reason: reason.clone(),
                            handoff_message: context_summary,
                        },
                    )
                    .await;
                Ok(ToolOutput::ok(format!(
                    "Handoff to '{target_id}' scheduled (reason: {reason})."
                )))
            }
            HandoffMode::Inline => {
                let child_ctx = derive_child_context(
                    ctx,
                    self.policy.allowed_capabilities.as_ref(),
                    target.capabilities(),
                    &self.budget,
                    self.policy.max_nesting_depth,
                )?;
                let msg = context_summary.unwrap_or_else(|| reason.clone());
                let out = target.run(child_ctx, RunInput::new(msg)).await?;
                for _ in 0..out.turns.max(1) {
                    self.budget.record_turn()?;
                }
                self.budget
                    .record_usage(out.usage, extract_output_cost(&out))?;
                let child_taint = out
                    .metadata
                    .get("rago.taint")
                    .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
                    .unwrap_or(TaintLevel::Trusted);
                let mut tool_out = ToolOutput::ok(out.text);
                tool_out.taint = ctx.taint.max(child_taint);
                Ok(tool_out)
            }
        }
    }
}

/// Controls how much conversation history `SwarmRunner` forwards across multi-hop handoffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SwarmContextMode {
    /// Carries full conversation history across all handoff hops.
    #[default]
    FullHistory,
    /// Token-lean mode: forwards only the concise handoff summary and original user request
    /// without replaying raw multi-hop history.
    SummaryOnly,
}

/// Autonomous multi-hop Swarm orchestrator driven by LLM-invoked `HandoffTool` signals.
///
/// Implements `rago_core::Member` so a Swarm can be composed inside a `Team`, `Workflow`, or `StateGraph`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SwarmCheckpointState {
    current_id: String,
    current_msg: String,
    original_message: String,
    history: Vec<Message>,
    local_trace: Vec<String>,
    hop: usize,
    child_checkpoint_id: String,
    total_usage: TokenUsage,
    total_turns: u32,
    effective_taint: TaintLevel,
}

#[derive(Clone)]
pub struct SwarmRunner {
    id: String,
    name: String,
    entry_member_id: String,
    members: HashMap<String, Arc<dyn Member>>,
    signal: HandoffSignal,
    budget_spec: BudgetSpec,
    allowed_capabilities: Option<BTreeSet<ToolCapability>>,
    max_handoffs: usize,
    max_nesting_depth: u32,
    context_mode: SwarmContextMode,
    aggregated_caps: Vec<ToolCapability>,
    trace: Arc<RwLock<Vec<String>>>,
    storage: Option<Arc<dyn Storage>>,
}

impl SwarmRunner {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        entry_member_id: impl Into<String>,
        members: Vec<Arc<dyn Member>>,
        signal: HandoffSignal,
    ) -> Result<Self, RagoError> {
        let entry = entry_member_id.into();
        let mut map = HashMap::with_capacity(members.len());
        let mut caps: Vec<ToolCapability> = Vec::new();
        for m in members {
            caps.extend_from_slice(m.capabilities());
            let mid = m.id().to_string();
            if map.insert(mid.clone(), m).is_some() {
                return Err(RagoError::InvalidSpec(format!(
                    "duplicate member id '{mid}' in SwarmRunner"
                )));
            }
        }
        if !map.contains_key(&entry) {
            return Err(RagoError::InvalidSpec(format!(
                "SwarmRunner entry member '{entry}' not found"
            )));
        }
        caps.sort();
        caps.dedup();
        Ok(Self {
            id: id.into(),
            name: name.into(),
            entry_member_id: entry,
            members: map,
            signal,
            budget_spec: BudgetSpec::default(),
            allowed_capabilities: None,
            max_handoffs: 8,
            max_nesting_depth: DEFAULT_MAX_NESTING_DEPTH,
            context_mode: SwarmContextMode::FullHistory,
            aggregated_caps: caps,
            trace: Arc::new(RwLock::new(Vec::new())),
            storage: None,
        })
    }

    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn with_context_mode(mut self, mode: SwarmContextMode) -> Self {
        self.context_mode = mode;
        self
    }

    pub fn with_budget(mut self, budget_spec: BudgetSpec) -> Self {
        self.budget_spec = budget_spec;
        self
    }

    pub fn with_allowed_capabilities(mut self, caps: BTreeSet<ToolCapability>) -> Self {
        self.allowed_capabilities = Some(caps);
        self
    }

    pub fn with_max_handoffs(mut self, max_handoffs: usize) -> Self {
        self.max_handoffs = max_handoffs;
        self
    }

    pub fn with_max_nesting_depth(mut self, depth: u32) -> Self {
        self.max_nesting_depth = depth;
        self
    }

    pub async fn handoff_trace(&self) -> Vec<String> {
        self.trace.read().await.clone()
    }

    /// Resumes a paused Swarm HITL checkpoint after human approval (#31).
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
        while let Some(evt) = stream.next().await {
            if let RunEvent::RunCompleted { output } = evt? {
                final_output = Some(output);
            }
        }
        final_output.ok_or_else(|| {
            RagoError::Internal("resumed swarm stream ended without RunCompleted event".to_string())
        })
    }
}

#[async_trait]
impl Member for SwarmRunner {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &[ToolCapability] {
        &self.aggregated_caps
    }

    #[tracing::instrument(skip_all, fields(swarm_id = %self.id, run_id = %ctx.run_id))]
    async fn run(&self, ctx: RunContext, input: RunInput) -> Result<RunOutput, RagoError> {
        let mut stream = self.run_stream(ctx, input).await?;
        let mut final_output: Option<RunOutput> = None;
        while let Some(evt) = stream.next().await {
            if let RunEvent::RunCompleted { output } = evt? {
                final_output = Some(output);
            }
        }
        final_output.ok_or_else(|| {
            RagoError::Internal("swarm stream ended without RunCompleted event".to_string())
        })
    }

    #[tracing::instrument(skip_all, fields(swarm_id = %self.id, run_id = %ctx.run_id))]
    async fn run_stream(
        &self,
        ctx: RunContext,
        input: RunInput,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let swarm = self.clone();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let res = execute_swarm(&swarm, ctx, input, &tx).await;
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
                "cannot resume Swarm checkpoint without configured Storage".to_string(),
            )
        })?;
        // S21: Verify tenant/subject/run ownership BEFORE atomically consuming the checkpoint.
        let cp = rago_core::take_checkpoint_verified(storage.as_ref(), checkpoint_id, &ctx).await?;
        let saved: SwarmCheckpointState = serde_json::from_value(cp.state_json)?;
        ctx.run_id = cp.run_id;
        ctx.session_id = cp.session_id;
        ctx.tenant_id = cp.tenant_id;
        ctx.elevate_taint(cp.taint);
        ctx.elevate_data_classification(cp.data_classification);

        let swarm = self.clone();
        let decision_owned = decision.to_string();
        let (tx, rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);

        tokio::spawn(async move {
            let res = execute_swarm_loop(
                &swarm,
                ctx,
                saved.original_message,
                saved.current_id,
                saved.current_msg,
                saved.history,
                saved.local_trace,
                saved.hop,
                saved.total_usage,
                saved.total_turns,
                saved.effective_taint,
                Some((saved.child_checkpoint_id, decision_owned, feedback)),
                &tx,
            )
            .await;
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

async fn execute_swarm(
    swarm: &SwarmRunner,
    parent_ctx: RunContext,
    input: RunInput,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(), RagoError> {
    let taint = parent_ctx.taint;
    // #130: hand-offs replay this transcript to every member as swarm-owned history, so anything a
    // client could forge must be removed before the first hop.
    let history = if input.client_history {
        rago_core::strip_unverified_client_parts(input.history, |_| false)
    } else {
        input.history
    };
    execute_swarm_loop(
        swarm,
        parent_ctx,
        input.message.clone(),
        swarm.entry_member_id.clone(),
        input.message,
        history,
        Vec::new(),
        0,
        TokenUsage::default(),
        0,
        taint,
        None,
        tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_swarm_loop(
    swarm: &SwarmRunner,
    parent_ctx: RunContext,
    original_message: String,
    mut current_id: String,
    mut current_msg: String,
    mut history: Vec<Message>,
    mut local_trace: Vec<String>,
    start_hop: usize,
    mut total_usage: TokenUsage,
    mut total_turns: u32,
    mut effective_taint: TaintLevel,
    mut pending_resume: Option<(String, String, Option<String>)>,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(), RagoError> {
    let _ = tx
        .send(Ok(RunEvent::RunStarted {
            run_id: parent_ctx.run_id.clone(),
            session_id: parent_ctx.session_id.clone(),
            agent_id: swarm.id.clone(),
        }))
        .await;

    let swarm_run_id = parent_ctx.run_id.clone();
    swarm.signal.clear_run(&swarm_run_id).await;

    let swarm_budget = BudgetTracker::from_spec(&swarm.budget_spec);

    for hop in start_hop..=swarm.max_handoffs {
        if parent_ctx.cancel.is_cancelled() {
            swarm.signal.clear_run(&swarm_run_id).await;
            return Err(RagoError::Cancelled);
        }

        let member = swarm.members.get(&current_id).ok_or_else(|| {
            RagoError::InvalidSpec(format!(
                "swarm handoff target '{current_id}' does not exist"
            ))
        })?;

        if pending_resume.is_none() {
            local_trace.push(current_id.clone());
        }

        let mut child_ctx = derive_child_context(
            &parent_ctx,
            swarm.allowed_capabilities.as_ref(),
            member.capabilities(),
            &swarm_budget,
            swarm.max_nesting_depth,
        )?;
        child_ctx.elevate_taint(effective_taint);
        child_ctx
            .metadata
            .insert(SWARM_RUN_ID_KEY.to_string(), json!(swarm_run_id));

        let (outcome, final_streamed_text) = if let Some((child_cp_id, decision, feedback)) =
            pending_resume.take()
        {
            let stream = member
                .resume_approval_stream(child_ctx, &child_cp_id, &decision, feedback)
                .await?;
            collect_forwarded_stream_tracked(&parent_ctx.run_id, member.id(), stream, tx).await?
        } else {
            let child_input = match swarm.context_mode {
                SwarmContextMode::FullHistory => {
                    RunInput::new(current_msg.clone()).with_history(history.clone())
                }
                SwarmContextMode::SummaryOnly => RunInput::new(current_msg.clone()),
            };
            let stream = member.run_stream(child_ctx, child_input).await?;
            collect_forwarded_stream_tracked(&parent_ctx.run_id, member.id(), stream, tx).await?
        };

        let out = match outcome {
            ChildMemberOutcome::Completed(out) => out,
            ChildMemberOutcome::Paused(paused) => {
                let swarm_cp_id = format!("swarm_cp_{}", Uuid::new_v4());
                let state = SwarmCheckpointState {
                    current_id: current_id.clone(),
                    current_msg: current_msg.clone(),
                    original_message: original_message.clone(),
                    history: history.clone(),
                    local_trace: local_trace.clone(),
                    hop,
                    child_checkpoint_id: paused.checkpoint_id.clone(),
                    total_usage,
                    total_turns,
                    effective_taint,
                };
                if let Some(store) = &swarm.storage {
                    store
                        .save_checkpoint(&RunCheckpoint {
                            checkpoint_id: swarm_cp_id.clone(),
                            run_id: parent_ctx.run_id.clone(),
                            session_id: parent_ctx.session_id.clone(),
                            tenant_id: parent_ctx.tenant_id.clone(),
                            subject_id: parent_ctx.principal.as_ref().map(|p| p.subject_id.clone()),
                            agent_id: swarm.id.clone(),
                            state_json: serde_json::to_value(&state)?,
                            taint: effective_taint,
                            data_classification: parent_ctx.data_classification,
                            created_at: Utc::now(),
                        })
                        .await?;
                } else {
                    return Err(RagoError::Storage(
                        "Swarm child paused for HITL approval, but SwarmRunner has no configured Storage"
                            .to_string(),
                    ));
                }
                let _ = tx
                    .send(Ok(RunEvent::ApprovalRequired {
                        checkpoint_id: swarm_cp_id.clone(),
                        tool_name: paused.tool_name,
                        capability: paused.capability,
                        summary: paused.summary,
                        diff_preview: paused.diff_preview,
                    }))
                    .await;
                let _ = tx
                    .send(Ok(RunEvent::RunPaused {
                        checkpoint_id: swarm_cp_id,
                    }))
                    .await;
                return Ok(());
            }
        };

        if let Some(child_taint) = out
            .metadata
            .get("rago.taint")
            .and_then(|v| serde_json::from_value::<TaintLevel>(v.clone()).ok())
        {
            effective_taint = effective_taint.max(child_taint);
        }

        for _ in 0..out.turns.max(1) {
            swarm_budget.record_turn()?;
        }
        swarm_budget.record_usage(out.usage, extract_output_cost(&out))?;
        total_usage.add_assign(out.usage);
        total_turns = total_turns.saturating_add(out.turns);

        history.push(Message::user(current_msg.clone()));
        history.push(Message::assistant(format!("[{current_id}]: {}", out.text)));

        if let Some(req) = swarm.signal.take_for_run(&swarm_run_id).await {
            if hop >= swarm.max_handoffs {
                swarm.signal.clear_run(&swarm_run_id).await;
                return Err(RagoError::BudgetExceeded(format!(
                    "swarm exceeded max_handoffs ({}) while transferring to '{}'",
                    swarm.max_handoffs, req.target_member_id
                )));
            }
            if !swarm.members.contains_key(&req.target_member_id) {
                swarm.signal.clear_run(&swarm_run_id).await;
                return Err(RagoError::InvalidSpec(format!(
                    "swarm handoff requested unknown member '{}'",
                    req.target_member_id
                )));
            }
            current_id = req.target_member_id;
            current_msg = match req.handoff_message {
                Some(summary) if !summary.trim().is_empty() => format!(
                    "Handoff from previous specialist (reason: {}):\n{}\n\nOriginal request:\n{}",
                    req.reason, summary, original_message
                ),
                _ => format!(
                    "Handoff from previous specialist (reason: {}):\n{}",
                    req.reason, original_message
                ),
            };
        } else {
            swarm.signal.clear_run(&swarm_run_id).await;
            *swarm.trace.write().await = local_trace.clone();
            let mut metadata = BTreeMap::new();
            metadata.insert("rago.swarm.trace".to_string(), json!(local_trace));
            metadata.insert("rago.swarm.final_member".to_string(), json!(current_id));
            metadata.insert("rago.taint".to_string(), json!(effective_taint));
            metadata.insert(
                "rago.cost_usd".to_string(),
                json!(swarm_budget.snapshot().cost_usd_used),
            );

            // #91a: Only emit fallback root TextDelta if the final member did NOT already stream TextDelta.
            if !final_streamed_text && !out.text.is_empty() {
                let _ = tx
                    .send(Ok(RunEvent::TextDelta {
                        text: out.text.clone(),
                    }))
                    .await;
            }
            let _ = tx
                .send(Ok(RunEvent::RunCompleted {
                    output: RunOutput {
                        run_id: parent_ctx.run_id.clone(),
                        text: out.text,
                        usage: total_usage,
                        turns: total_turns,
                        messages: history,
                        metadata,
                    },
                }))
                .await;
            return Ok(());
        }
    }

    Err(RagoError::BudgetExceeded(format!(
        "swarm exceeded max_handoffs ({})",
        swarm.max_handoffs
    )))
}

/// Extracts estimated USD cost reported by a child `Member` in `RunOutput.metadata` (#68).
pub(crate) fn extract_output_cost(out: &RunOutput) -> f64 {
    out.metadata
        .get("rago.cost_usd")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PausedChildInfo {
    pub checkpoint_id: String,
    pub tool_name: String,
    pub capability: ToolCapability,
    pub summary: String,
    pub diff_preview: Option<String>,
}

pub(crate) enum ChildMemberOutcome {
    Completed(RunOutput),
    Paused(PausedChildInfo),
}

pub(crate) async fn collect_forwarded_stream(
    parent_run_id: &str,
    child_id: &str,
    stream: BoxStream<'static, Result<RunEvent, RagoError>>,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<ChildMemberOutcome, RagoError> {
    let (outcome, _) =
        collect_forwarded_stream_tracked(parent_run_id, child_id, stream, tx).await?;
    Ok(outcome)
}

/// Forwards child `RunEvent`s wrapped in `SubAgentEvent` and returns `(outcome, streamed_any_text)` (#91a).
pub(crate) async fn collect_forwarded_stream_tracked(
    parent_run_id: &str,
    child_id: &str,
    mut stream: BoxStream<'static, Result<RunEvent, RagoError>>,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<(ChildMemberOutcome, bool), RagoError> {
    let mut final_out = None;
    let mut paused_info: Option<PausedChildInfo> = None;
    let mut streamed_text = false;
    while let Some(evt_res) = stream.next().await {
        let evt = evt_res?;
        match &evt {
            RunEvent::TextDelta { text } if !text.is_empty() => {
                streamed_text = true;
            }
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
                paused_info = Some(PausedChildInfo {
                    checkpoint_id: checkpoint_id.clone(),
                    tool_name: tool_name.clone(),
                    capability: *capability,
                    summary: summary.clone(),
                    diff_preview: diff_preview.clone(),
                });
            }
            _ => {}
        }
        let _ = tx
            .send(Ok(RunEvent::SubAgentEvent {
                parent_run_id: parent_run_id.to_string(),
                child_agent_id: child_id.to_string(),
                event: Box::new(evt),
            }))
            .await;
    }
    if let Some(out) = final_out {
        return Ok((ChildMemberOutcome::Completed(out), streamed_text));
    }
    if let Some(paused) = paused_info {
        return Ok((ChildMemberOutcome::Paused(paused), streamed_text));
    }
    Err(RagoError::Internal(format!(
        "child member '{child_id}' completed without RunOutput"
    )))
}

async fn run_member_with_forwarding(
    parent_run_id: &str,
    member: &Arc<dyn Member>,
    child_ctx: RunContext,
    child_input: RunInput,
    tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
) -> Result<ChildMemberOutcome, RagoError> {
    let stream = member.run_stream(child_ctx, child_input).await?;
    collect_forwarded_stream(parent_run_id, member.id(), stream, tx).await
}
