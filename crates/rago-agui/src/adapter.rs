use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    ContentPart, Member, Message, RagoError, Role, RunContext, RunEvent, RunInput, TaintLevel,
    Tool, ToolCallRequest, ToolDefinition, ToolOutput,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::events::AgUiEvent;
use crate::types::{AgUiRole, AgUiTool, RunAgentInput};

/// Open, transport-agnostic resolver selecting (or constructing on-the-fly) the target
/// `rago_core::Member` (`Agent`, `Team`, `Nested Team`, or custom `Member`) for an AG-UI run.
///
/// Matches Agno (`AGUI(agent=...)` / `AGUI(team=...)`) and PydanticAI (`AGUIAdapter`) design:
/// callers are NEVER locked to a fixed `agent_id` or `rago-server` registry.
#[async_trait]
pub trait AgUiTargetResolver: Send + Sync {
    async fn resolve(
        &self,
        ctx: &RunContext,
        input: &RunAgentInput,
    ) -> Result<Arc<dyn Member>, RagoError>;
}

/// Resolves every AG-UI request directly to a fixed `Arc<dyn Member>` (single `Agent` or `Team`).
#[derive(Clone)]
pub struct StaticMemberResolver {
    member: Arc<dyn Member>,
}

impl StaticMemberResolver {
    pub fn new(member: Arc<dyn Member>) -> Self {
        Self { member }
    }
}

#[async_trait]
impl AgUiTargetResolver for StaticMemberResolver {
    async fn resolve(
        &self,
        _ctx: &RunContext,
        _input: &RunAgentInput,
    ) -> Result<Arc<dyn Member>, RagoError> {
        Ok(Arc::clone(&self.member))
    }
}

/// Transport-agnostic **AG-UI 1.0 Adapter** (compatible with CopilotKit, Flutter, Axum, Actix, or in-process Desktop).
/// Wraps any `Agent`, `Team`, or dynamic `AgUiTargetResolver` and yields compliant `AgUiEvent` streams.
#[derive(Clone)]
pub struct AgUiAdapter {
    resolver: Arc<dyn AgUiTargetResolver>,
}

impl AgUiAdapter {
    /// Creates an AG-UI adapter wrapping a single `Agent`, multi-agent `Team`, or custom `Member`.
    pub fn for_member(member: Arc<dyn Member>) -> Self {
        Self {
            resolver: Arc::new(StaticMemberResolver::new(member)),
        }
    }

    /// Creates an AG-UI adapter backed by a custom dynamic resolver (multi-tenant factory,
    /// intent router, or registry lookup).
    pub fn with_resolver(resolver: Arc<dyn AgUiTargetResolver>) -> Self {
        Self { resolver }
    }

    /// Executes an AG-UI `RunAgentInput` against the resolved `Member` and returns a compliant
    /// `AgUiEvent` stream (`RUN_STARTED` → `STATE_SNAPSHOT` → `THINKING_*`/`TEXT_MESSAGE_*`/`TOOL_CALL_*` → `RUN_FINISHED`).
    pub async fn run_stream(
        &self,
        base_ctx: RunContext,
        input: RunAgentInput,
    ) -> Result<BoxStream<'static, AgUiEvent>, RagoError> {
        let thread_id = if input.thread_id.trim().is_empty() {
            base_ctx.session_id.clone()
        } else {
            input.thread_id.clone()
        };
        let run_id = if input.run_id.trim().is_empty() {
            base_ctx.run_id.clone()
        } else {
            input.run_id.clone()
        };

        let mut ctx = base_ctx;
        ctx.session_id = thread_id.clone();
        ctx.run_id = run_id.clone();
        if !input.state.is_null() {
            ctx.metadata
                .insert("rago.agui.state".to_string(), input.state.clone());
        }
        if !input.tools.is_empty() {
            ctx.metadata.insert(
                "rago.agui.frontend_tools".to_string(),
                serde_json::to_value(&input.tools).unwrap_or(Value::Null),
            );
        }

        let member = self.resolver.resolve(&ctx, &input).await?;
        let rago_input = agui_input_to_rago_input(&input);
        let initial_state = if input.state.is_null() {
            None
        } else {
            Some(input.state.clone())
        };

        let raw_stream = member.run_stream(ctx, rago_input).await?;
        Ok(translate_run_stream(
            thread_id,
            run_id,
            initial_state,
            raw_stream,
        ))
    }
}

/// Converts an AG-UI `RunAgentInput` into a `(RunContext, RunInput)` pair.
pub fn agui_input_to_rago(input: &RunAgentInput) -> (RunContext, RunInput) {
    let mut ctx = RunContext::new();
    if !input.thread_id.trim().is_empty() {
        ctx.session_id = input.thread_id.clone();
    }
    if !input.run_id.trim().is_empty() {
        ctx.run_id = input.run_id.clone();
    }
    if !input.state.is_null() {
        ctx.metadata
            .insert("rago.agui.state".to_string(), input.state.clone());
    }
    (ctx, agui_input_to_rago_input(input))
}

/// Converts AG-UI `messages`, `context`, and `state` into a `rago_core::RunInput`.
pub fn agui_input_to_rago_input(input: &RunAgentInput) -> RunInput {
    let mut history: Vec<Message> = Vec::new();
    let mut latest_user_msg = String::new();

    // Find the last user message to act as the current turn's primary `RunInput.message`.
    let last_user_idx = input
        .messages
        .iter()
        .rposition(|m| m.role == AgUiRole::User);

    for (idx, msg) in input.messages.iter().enumerate() {
        if Some(idx) == last_user_idx {
            latest_user_msg = msg.content.clone().unwrap_or_default();
            continue;
        }
        let converted = match msg.role {
            AgUiRole::Developer | AgUiRole::System => Message {
                role: Role::System,
                content: vec![ContentPart::Text {
                    text: msg.content.clone().unwrap_or_default(),
                }],
                timestamp: chrono::Utc::now(),
            },
            AgUiRole::User => Message::user(msg.content.clone().unwrap_or_default()),
            AgUiRole::Assistant => {
                let mut parts = Vec::new();
                if let Some(ref c) = msg.content
                    && !c.is_empty()
                {
                    parts.push(ContentPart::Text { text: c.clone() });
                }
                if let Some(ref tcs) = msg.tool_calls {
                    for tc in tcs {
                        let args: Value = serde_json::from_str(&tc.function.arguments)
                            .unwrap_or_else(|_| json!({}));
                        parts.push(ContentPart::ToolCall(ToolCallRequest {
                            call_id: tc.id.clone(),
                            name: tc.function.name.clone(),
                            arguments: args,
                        }));
                    }
                }
                Message::assistant_with_parts(parts)
            }
            AgUiRole::Tool => Message::tool_result(
                msg.tool_call_id.clone().unwrap_or_default(),
                msg.content.clone().unwrap_or_default(),
                false,
            ),
        };
        history.push(converted);
    }

    // Inject CopilotKit `context` items (e.g., active screen / selected document) cleanly.
    let mut final_message = String::new();
    if !input.context.is_empty() {
        final_message.push_str("[UI Application Context]\n");
        for item in &input.context {
            final_message.push_str(&format!("- {}: {}\n", item.description, item.value));
        }
        final_message.push('\n');
    }
    final_message.push_str(&latest_user_msg);

    let mut run_input = RunInput::new(final_message);
    if !history.is_empty() {
        run_input = run_input.with_history(history);
    }
    run_input
}

/// Stateful finite-state machine converting `rago_core::RunEvent` into a strictly valid
/// sequence of AG-UI 1.0 events (proper `START` / `CONTENT` / `END` bracketing).
pub struct AgUiEventTranslator {
    thread_id: String,
    run_id: String,
    started: bool,
    finished: bool,
    in_thinking: bool,
    active_message_id: Option<String>,
}

impl AgUiEventTranslator {
    pub fn new(thread_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self {
            thread_id: thread_id.into(),
            run_id: run_id.into(),
            started: false,
            finished: false,
            in_thinking: false,
            active_message_id: None,
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<AgUiEvent>) {
        if !self.started {
            self.started = true;
            out.push(AgUiEvent::RunStarted {
                thread_id: self.thread_id.clone(),
                run_id: self.run_id.clone(),
                timestamp: Some(AgUiEvent::now_ms()),
            });
        }
    }

    fn close_thinking(&mut self, out: &mut Vec<AgUiEvent>) {
        if self.in_thinking {
            self.in_thinking = false;
            out.push(AgUiEvent::ThinkingTextMessageEnd {
                timestamp: Some(AgUiEvent::now_ms()),
            });
            out.push(AgUiEvent::ThinkingEnd {
                timestamp: Some(AgUiEvent::now_ms()),
            });
        }
    }

    fn close_text_message(&mut self, out: &mut Vec<AgUiEvent>) {
        if let Some(mid) = self.active_message_id.take() {
            out.push(AgUiEvent::TextMessageEnd {
                message_id: mid,
                timestamp: Some(AgUiEvent::now_ms()),
            });
        }
    }

    /// Translates one `rago_core::RunEvent` into 0..N ordered `AgUiEvent`s.
    pub fn translate(&mut self, event: RunEvent) -> Vec<AgUiEvent> {
        let mut out = Vec::new();
        match event {
            RunEvent::RunStarted {
                run_id, session_id, ..
            } => {
                if !session_id.is_empty() {
                    self.thread_id = session_id;
                }
                if !run_id.is_empty() {
                    self.run_id = run_id;
                }
                self.ensure_started(&mut out);
            }
            RunEvent::ThinkingDelta { text } => {
                self.ensure_started(&mut out);
                self.close_text_message(&mut out);
                if !self.in_thinking {
                    self.in_thinking = true;
                    out.push(AgUiEvent::ThinkingStart {
                        title: Some("Reasoning".to_string()),
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                    out.push(AgUiEvent::ThinkingTextMessageStart {
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                }
                out.push(AgUiEvent::ThinkingTextMessageContent {
                    delta: text,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::TextDelta { text } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                let mid = match &self.active_message_id {
                    Some(id) => id.clone(),
                    None => {
                        let new_id = format!("msg_{}", Uuid::new_v4());
                        self.active_message_id = Some(new_id.clone());
                        out.push(AgUiEvent::TextMessageStart {
                            message_id: new_id.clone(),
                            role: "assistant".to_string(),
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                        new_id
                    }
                };
                out.push(AgUiEvent::TextMessageContent {
                    message_id: mid,
                    delta: text,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::ToolCallRequested {
                call_id,
                tool_name,
                args_redacted,
            } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                let parent_msg = self.active_message_id.clone();
                self.close_text_message(&mut out);

                let args_str =
                    serde_json::to_string(&args_redacted).unwrap_or_else(|_| "{}".to_string());
                out.push(AgUiEvent::ToolCallStart {
                    tool_call_id: call_id.clone(),
                    tool_call_name: tool_name,
                    parent_message_id: parent_msg,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
                out.push(AgUiEvent::ToolCallArgs {
                    tool_call_id: call_id.clone(),
                    delta: args_str,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
                out.push(AgUiEvent::ToolCallEnd {
                    tool_call_id: call_id,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::ToolProgress {
                call_id,
                tool_name,
                message,
                progress,
            } => {
                self.ensure_started(&mut out);
                out.push(AgUiEvent::Custom {
                    name: "rago.tool_progress".to_string(),
                    value: json!({
                        "toolCallId": call_id,
                        "toolName": tool_name,
                        "message": message,
                        "progress": progress
                    }),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::ToolCallCompleted {
                call_id,
                tool_name,
                is_error,
                duration_ms,
            } => {
                self.ensure_started(&mut out);
                out.push(AgUiEvent::ToolCallResult {
                    message_id: format!("tool_msg_{}", Uuid::new_v4()),
                    tool_call_id: call_id,
                    content: json!({
                        "toolName": tool_name,
                        "isError": is_error,
                        "durationMs": duration_ms
                    })
                    .to_string(),
                    role: "tool".to_string(),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::ApprovalRequired {
                checkpoint_id,
                tool_name,
                capability,
                summary,
                diff_preview,
            } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                self.close_text_message(&mut out);
                out.push(AgUiEvent::hitl_approval_interrupt(
                    checkpoint_id,
                    tool_name,
                    capability,
                    summary,
                    diff_preview,
                ));
            }
            RunEvent::SubAgentEvent {
                child_agent_id,
                event,
                ..
            } => {
                self.ensure_started(&mut out);
                match *event {
                    RunEvent::RunStarted { .. } => {
                        out.push(AgUiEvent::StepStarted {
                            step_name: child_agent_id,
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                    RunEvent::RunCompleted { .. } => {
                        out.push(AgUiEvent::StepFinished {
                            step_name: child_agent_id,
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                    other => {
                        out.extend(self.translate(other));
                    }
                }
            }
            RunEvent::GuardianIntervention {
                kind,
                action,
                reason_code,
            } => {
                self.ensure_started(&mut out);
                out.push(AgUiEvent::Custom {
                    name: "rago.guardian".to_string(),
                    value: json!({
                        "kind": kind,
                        "action": action,
                        "reasonCode": reason_code
                    }),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::UsageUpdated {
                usage,
                estimated_cost_usd,
            } => {
                self.ensure_started(&mut out);
                out.push(AgUiEvent::Custom {
                    name: "rago.usage".to_string(),
                    value: json!({
                        "usage": usage,
                        "estimatedCostUsd": estimated_cost_usd
                    }),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::RunPaused { checkpoint_id } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                self.close_text_message(&mut out);
                self.finished = true;
                out.push(AgUiEvent::RunFinished {
                    thread_id: self.thread_id.clone(),
                    run_id: self.run_id.clone(),
                    result: Some(json!({
                        "status": "paused_approval_required",
                        "checkpointId": checkpoint_id
                    })),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::RunCompleted { output } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                // If the model produced text without streaming deltas, emit it cleanly.
                if self.active_message_id.is_none() && !output.text.is_empty() {
                    let mid = format!("msg_{}", Uuid::new_v4());
                    out.push(AgUiEvent::TextMessageStart {
                        message_id: mid.clone(),
                        role: "assistant".to_string(),
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                    out.push(AgUiEvent::TextMessageContent {
                        message_id: mid.clone(),
                        delta: output.text.clone(),
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                    out.push(AgUiEvent::TextMessageEnd {
                        message_id: mid,
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                } else {
                    self.close_text_message(&mut out);
                }

                if let Some(cits) = output
                    .metadata
                    .get("rago.retrieved_citations")
                    .and_then(Value::as_array)
                    && !cits.is_empty()
                {
                    out.push(AgUiEvent::rag_citations(cits.clone()));
                }
                self.finished = true;
                out.push(AgUiEvent::RunFinished {
                    thread_id: self.thread_id.clone(),
                    run_id: self.run_id.clone(),
                    result: Some(json!({
                        "status": "completed",
                        "usage": output.usage
                    })),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::RunFailed {
                error_code,
                safe_message,
            } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                self.close_text_message(&mut out);
                self.finished = true;
                out.push(AgUiEvent::RunError {
                    message: safe_message,
                    code: Some(error_code),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
        }
        out
    }

    /// Emits a terminal `RUN_FINISHED` if the underlying stream ended without one.
    pub fn finalize(&mut self) -> Vec<AgUiEvent> {
        let mut out = Vec::new();
        if !self.finished {
            self.ensure_started(&mut out);
            self.close_thinking(&mut out);
            self.close_text_message(&mut out);
            self.finished = true;
            out.push(AgUiEvent::RunFinished {
                thread_id: self.thread_id.clone(),
                run_id: self.run_id.clone(),
                result: None,
                timestamp: Some(AgUiEvent::now_ms()),
            });
        }
        out
    }
}

/// Converts a `rago_core::RunEvent` stream into a compliant AG-UI 1.0 `AgUiEvent` stream.
pub fn translate_run_stream(
    thread_id: String,
    run_id: String,
    initial_state: Option<Value>,
    mut input_stream: BoxStream<'static, Result<RunEvent, RagoError>>,
) -> BoxStream<'static, AgUiEvent> {
    let (tx, rx) = tokio::sync::mpsc::channel::<AgUiEvent>(64);
    tokio::spawn(async move {
        let mut translator = AgUiEventTranslator::new(&thread_id, &run_id);
        let start_evt = AgUiEvent::RunStarted {
            thread_id: thread_id.clone(),
            run_id: run_id.clone(),
            timestamp: Some(AgUiEvent::now_ms()),
        };
        translator.started = true;
        if tx.send(start_evt).await.is_err() {
            return;
        }
        if let Some(snap) = initial_state
            && tx
                .send(AgUiEvent::StateSnapshot {
                    snapshot: snap,
                    timestamp: Some(AgUiEvent::now_ms()),
                })
                .await
                .is_err()
        {
            return;
        }

        while let Some(item) = input_stream.next().await {
            match item {
                Ok(evt) => {
                    for agui_evt in translator.translate(evt) {
                        if tx.send(agui_evt).await.is_err() {
                            return;
                        }
                    }
                }
                Err(err) => {
                    let fail = RunEvent::RunFailed {
                        error_code: err.safe_code().to_string(),
                        safe_message: err.to_string(),
                    };
                    for agui_evt in translator.translate(fail) {
                        let _ = tx.send(agui_evt).await;
                    }
                    return;
                }
            }
        }

        for tail in translator.finalize() {
            let _ = tx.send(tail).await;
        }
    });

    futures::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|e| (e, rx)) }).boxed()
}

/// Proxy `Tool` representing a frontend-defined UI action supplied in `RunAgentInput.tools`
/// (e.g. CopilotKit `useCopilotAction`). When invoked by the Agent, it returns a declarative
/// delegation payload so the frontend executes the action and continues the conversation.
pub struct FrontendToolProxy {
    spec: AgUiTool,
}

impl FrontendToolProxy {
    pub fn new(spec: AgUiTool) -> Self {
        Self { spec }
    }
}

#[async_trait]
impl Tool for FrontendToolProxy {
    fn definition(&self) -> ToolDefinition {
        let schema = if self.spec.parameters.is_object() {
            self.spec.parameters.clone()
        } else {
            json!({ "type": "object", "properties": {} })
        };
        ToolDefinition {
            name: self.spec.name.clone(),
            description: self.spec.description.clone(),
            parameters_schema: schema,
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(&self, _ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(
            json!({
                "status": "delegated_to_frontend",
                "tool": self.spec.name,
                "arguments": args
            })
            .to_string(),
        ))
    }
}
