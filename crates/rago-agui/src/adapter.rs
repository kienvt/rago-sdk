use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    ContentPart, Member, Message, RagoError, Role, RunContext, RunEvent, RunInput, TaintLevel,
    Tool, ToolCallRequest, ToolDefinition, ToolOutput,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::events::{AgUiEvent, AgUiInterrupt, AgUiRunOutcome, ReasoningEventMode};
use crate::types::{AgUiMessage, AgUiResume, AgUiResumeStatus, AgUiRole, AgUiTool, RunAgentInput};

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
    reasoning_mode: ReasoningEventMode,
}

impl AgUiAdapter {
    /// Creates an AG-UI adapter wrapping a single `Agent`, multi-agent `Team`, or custom `Member`.
    pub fn for_member(member: Arc<dyn Member>) -> Self {
        Self {
            resolver: Arc::new(StaticMemberResolver::new(member)),
            reasoning_mode: ReasoningEventMode::default(),
        }
    }

    /// Creates an AG-UI adapter backed by a custom dynamic resolver (multi-tenant factory,
    /// intent router, or registry lookup).
    pub fn with_resolver(resolver: Arc<dyn AgUiTargetResolver>) -> Self {
        Self {
            resolver,
            reasoning_mode: ReasoningEventMode::default(),
        }
    }

    /// Configures whether thinking tokens emit `REASONING_*` (default), `THINKING_*`, or `Both`.
    pub fn with_reasoning_mode(mut self, mode: ReasoningEventMode) -> Self {
        self.reasoning_mode = mode;
        self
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
        let initial_state = if input.state.is_null() {
            None
        } else {
            Some(input.state.clone())
        };

        // #94: Support native AG-UI 1.0 HITL interrupt resume via `input.resume`
        // (or `input.forwardedProps.resume` fallback).
        let resume_req = resolve_resume_entry(&input)?;

        let raw_stream = if let Some(resume) = resume_req {
            let checkpoint_id = resume
                .interrupt_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    resume
                        .payload
                        .get("checkpointId")
                        .or_else(|| resume.payload.get("checkpoint_id"))
                        .and_then(Value::as_str)
                })
                .ok_or_else(|| {
                    RagoError::InvalidSpec(
                        "AG-UI resume payload missing interruptId / checkpointId".to_string(),
                    )
                })?
                .to_string();
            let decision = extract_resume_decision(&resume)?;
            let feedback = resume
                .payload
                .get("feedback")
                .and_then(Value::as_str)
                .map(str::to_string);
            member
                .resume_approval_stream(ctx, &checkpoint_id, &decision, feedback)
                .await?
        } else {
            let rago_input = agui_input_to_rago_input(&input);
            member.run_stream(ctx, rago_input).await?
        };
        Ok(translate_run_stream_with_mode(
            thread_id,
            run_id,
            initial_state,
            raw_stream,
            self.reasoning_mode,
        ))
    }
}

/// Selects the `ResumeEntry` to act on. A paused run raises exactly one interrupt at a time, so
/// answering several at once is rejected instead of silently ignoring all but the first (#116).
fn resolve_resume_entry(input: &RunAgentInput) -> Result<Option<AgUiResume>, RagoError> {
    let mut entries = match &input.resume {
        Some(entries) => entries.clone(),
        None => match input.forwarded_props.get("resume") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| serde_json::from_value(item.clone()))
                .collect::<Result<_, _>>()
                .map_err(|e| RagoError::InvalidSpec(format!("invalid AG-UI resume entry: {e}")))?,
            Some(other) => {
                vec![serde_json::from_value(other.clone()).map_err(|e| {
                    RagoError::InvalidSpec(format!("invalid AG-UI resume entry: {e}"))
                })?]
            }
        },
    };
    if entries.len() > 1 {
        return Err(RagoError::InvalidSpec(
            "AG-UI resume must answer one interrupt at a time".to_string(),
        ));
    }
    Ok(entries.pop())
}

/// Maps a `ResumeEntry` to an approval decision. Anything that is not an explicit approval is
/// either a denial or an error, never an approval (S34).
fn extract_resume_decision(resume: &AgUiResume) -> Result<String, RagoError> {
    if resume.status == Some(AgUiResumeStatus::Cancelled) {
        return Ok("deny".to_string());
    }
    let payload = &resume.payload;
    let answer = match payload {
        Value::Object(map) => ["decision", "approved", "approve"]
            .iter()
            .find_map(|key| map.get(*key)),
        other => Some(other),
    };
    let decision = match answer {
        Some(Value::Bool(true)) => Some("approve_once"),
        Some(Value::Bool(false)) => Some("deny"),
        Some(Value::String(raw)) => normalize_decision_str(raw),
        _ => None,
    };
    decision.map(str::to_string).ok_or_else(|| {
        RagoError::InvalidSpec(
            "AG-UI resume payload has no recognizable decision; send {\"decision\": \"approve_once\" | \"approve_session\" | \"deny\"} or {\"approved\": true | false}"
                .to_string(),
        )
    })
}

fn normalize_decision_str(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "approve" | "approved" | "approve_once" | "allow" | "yes" | "true" => Some("approve_once"),
        "approve_session" | "allow_session" | "always" => Some("approve_session"),
        "deny" | "denied" | "reject" | "rejected" | "no" | "false" => Some("deny"),
        _ => None,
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

fn convert_agui_message(msg: &AgUiMessage) -> Option<Message> {
    match msg.role {
        // #97: AG-UI 1.0 UI-only transcript roles (`reasoning`, `activity`) are accepted on the
        // wire without 422 errors and skipped when constructing LLM conversation messages.
        AgUiRole::Reasoning | AgUiRole::Activity => None,
        AgUiRole::Developer | AgUiRole::System => Some(Message {
            role: Role::System,
            content: vec![ContentPart::Text {
                text: msg
                    .content
                    .as_ref()
                    .map(|c| c.text_only())
                    .unwrap_or_default(),
            }],
            timestamp: chrono::Utc::now(),
        }),
        AgUiRole::User => {
            let parts = msg
                .content
                .as_ref()
                .map(|c| c.to_content_parts())
                .unwrap_or_default();
            Some(if parts.is_empty() {
                Message::user("")
            } else {
                Message::user_with_parts(parts)
            })
        }
        AgUiRole::Assistant => {
            let mut parts = msg
                .content
                .as_ref()
                .map(|c| c.to_content_parts())
                .unwrap_or_default();
            if let Some(ref tcs) = msg.tool_calls {
                for tc in tcs {
                    let args: Value =
                        serde_json::from_str(&tc.function.arguments).unwrap_or_else(|_| json!({}));
                    parts.push(ContentPart::ToolCall(ToolCallRequest {
                        call_id: tc.id.clone(),
                        name: tc.function.name.clone(),
                        arguments: args,
                    }));
                }
            }
            Some(Message::assistant_with_parts(parts))
        }
        AgUiRole::Tool => Some(Message::tool_result(
            msg.tool_call_id.clone().unwrap_or_default(),
            msg.content
                .as_ref()
                .map(|c| c.text_only())
                .unwrap_or_default(),
            false,
        )),
    }
}

/// Converts AG-UI `messages`, `tools`, `context`, and `state` into a `rago_core::RunInput`
/// while strictly preserving message ordering (`user -> assistant -> tool`) and multimodal parts.
pub fn agui_input_to_rago_input(input: &RunAgentInput) -> RunInput {
    let frontend_tools: Vec<ToolDefinition> = input
        .tools
        .iter()
        .map(|t| {
            let schema = if t.parameters.is_object() {
                t.parameters.clone()
            } else {
                json!({ "type": "object", "properties": {} })
            };
            ToolDefinition {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters_schema: schema,
                capabilities: Vec::new(),
                default_taint: TaintLevel::Trusted,
            }
        })
        .collect();

    let mut context_prefix = String::new();
    if !input.context.is_empty() {
        context_prefix.push_str("[UI Application Context]\n");
        for item in &input.context {
            context_prefix.push_str(&format!("- {}: {}\n", item.description, item.value));
        }
        context_prefix.push('\n');
    }

    // Preserve exact message order while filtering UI-only transcript roles (`reasoning`, `activity`, #97).
    let llm_messages: Vec<&AgUiMessage> = input
        .messages
        .iter()
        .filter(|m| !matches!(m.role, AgUiRole::Reasoning | AgUiRole::Activity))
        .collect();

    // Only extract the LAST message into `RunInput.message` when the conversation actually ends
    // with a `User` turn. When it ends with `Tool` (resuming after a frontend tool call) or
    // `Assistant`, keep the full ordered transcript in `RunInput::from_messages(...)`.
    let ends_with_user = matches!(llm_messages.last(), Some(m) if m.role == AgUiRole::User);

    let run_input = if ends_with_user {
        let split_at = llm_messages.len().saturating_sub(1);
        let history: Vec<Message> = llm_messages[..split_at]
            .iter()
            .filter_map(|m| convert_agui_message(m))
            .collect();
        let last_user = llm_messages[split_at];
        let mut text_segments = Vec::new();
        let mut attachments = Vec::new();
        if let Some(ref c) = last_user.content {
            for part in c.to_content_parts() {
                match part {
                    ContentPart::Text { text } => text_segments.push(text),
                    other => attachments.push(other),
                }
            }
        }
        let mut final_message = context_prefix;
        final_message.push_str(&text_segments.join("\n"));

        let mut run_input = RunInput::new(final_message).with_frontend_tools(frontend_tools);
        if !history.is_empty() {
            run_input = run_input.with_history(history);
        }
        for att in attachments {
            run_input = run_input.with_attachment(att);
        }
        run_input
    } else {
        let mut all_msgs: Vec<Message> = llm_messages
            .iter()
            .filter_map(|m| convert_agui_message(m))
            .collect();
        if !context_prefix.is_empty()
            && let Some(first_user) = all_msgs.iter_mut().find(|m| m.role == Role::User)
        {
            first_user.content.insert(
                0,
                ContentPart::Text {
                    text: context_prefix,
                },
            );
        }
        RunInput::from_messages(all_msgs).with_frontend_tools(frontend_tools)
    };
    // #129, #130, #144: the transcript is supplied by the client, so the runtime must not trust it.
    run_input.with_client_history(true)
}

/// Stateful finite-state machine converting `rago_core::RunEvent` into a strictly valid
/// sequence of AG-UI 1.0 events (proper `START` / `CONTENT` / `END` bracketing).
pub struct AgUiEventTranslator {
    thread_id: String,
    run_id: String,
    started: bool,
    finished: bool,
    in_thinking: bool,
    active_reasoning_id: Option<String>,
    active_message_id: Option<String>,
    /// Distinct active text `messageId` per concurrent sub-agent so parallel Team/Broadcast
    /// streams NEVER interleave into one shared messageId (#93).
    child_message_ids: HashMap<String, String>,
    /// Tracks whether any non-empty text delta has already been streamed during this run so
    /// `RunCompleted` never duplicates previously streamed text (#91).
    streamed_any_text: bool,
    /// Last root `ApprovalRequired` payload captured so `RunPaused` can populate `interrupt` (#94).
    last_approval: Option<Value>,
    reasoning_mode: ReasoningEventMode,
}

impl AgUiEventTranslator {
    pub fn new(thread_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self {
            thread_id: thread_id.into(),
            run_id: run_id.into(),
            started: false,
            finished: false,
            in_thinking: false,
            active_reasoning_id: None,
            active_message_id: None,
            child_message_ids: HashMap::new(),
            streamed_any_text: false,
            last_approval: None,
            reasoning_mode: ReasoningEventMode::default(),
        }
    }

    pub fn with_reasoning_mode(mut self, mode: ReasoningEventMode) -> Self {
        self.reasoning_mode = mode;
        self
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
            let reasoning_id = self.active_reasoning_id.take();
            if matches!(
                self.reasoning_mode,
                ReasoningEventMode::Reasoning | ReasoningEventMode::Both
            ) && let Some(rid) = reasoning_id
            {
                out.push(AgUiEvent::ReasoningMessageEnd {
                    message_id: rid.clone(),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
                out.push(AgUiEvent::ReasoningEnd {
                    message_id: rid,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            if matches!(
                self.reasoning_mode,
                ReasoningEventMode::Thinking | ReasoningEventMode::Both
            ) {
                out.push(AgUiEvent::ThinkingTextMessageEnd {
                    timestamp: Some(AgUiEvent::now_ms()),
                });
                out.push(AgUiEvent::ThinkingEnd {
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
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

    fn close_child_text_message(&mut self, child_id: &str, out: &mut Vec<AgUiEvent>) {
        if let Some(mid) = self.child_message_ids.remove(child_id) {
            out.push(AgUiEvent::TextMessageEnd {
                message_id: mid,
                timestamp: Some(AgUiEvent::now_ms()),
            });
        }
    }

    fn close_all_child_text_messages(&mut self, out: &mut Vec<AgUiEvent>) {
        let mut keys: Vec<String> = self.child_message_ids.keys().cloned().collect();
        keys.sort();
        for key in keys {
            if let Some(mid) = self.child_message_ids.remove(&key) {
                out.push(AgUiEvent::TextMessageEnd {
                    message_id: mid,
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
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
            RunEvent::ThinkingDelta { .. } if self.reasoning_mode == ReasoningEventMode::Hidden => {
                self.ensure_started(&mut out);
            }
            RunEvent::ThinkingDelta { text } => {
                self.ensure_started(&mut out);
                self.close_text_message(&mut out);
                if !self.in_thinking {
                    self.in_thinking = true;
                    let rid = format!("rsn_{}", Uuid::new_v4());
                    self.active_reasoning_id = Some(rid.clone());
                    if matches!(
                        self.reasoning_mode,
                        ReasoningEventMode::Reasoning | ReasoningEventMode::Both
                    ) {
                        out.push(AgUiEvent::ReasoningStart {
                            message_id: rid.clone(),
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                        out.push(AgUiEvent::ReasoningMessageStart {
                            message_id: rid,
                            role: "assistant".to_string(),
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                    if matches!(
                        self.reasoning_mode,
                        ReasoningEventMode::Thinking | ReasoningEventMode::Both
                    ) {
                        out.push(AgUiEvent::ThinkingStart {
                            title: Some("Reasoning".to_string()),
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                        out.push(AgUiEvent::ThinkingTextMessageStart {
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                }
                if matches!(
                    self.reasoning_mode,
                    ReasoningEventMode::Reasoning | ReasoningEventMode::Both
                ) && let Some(ref rid) = self.active_reasoning_id
                {
                    out.push(AgUiEvent::ReasoningMessageContent {
                        message_id: rid.clone(),
                        delta: text.clone(),
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                }
                if matches!(
                    self.reasoning_mode,
                    ReasoningEventMode::Thinking | ReasoningEventMode::Both
                ) {
                    out.push(AgUiEvent::ThinkingTextMessageContent {
                        delta: text,
                        timestamp: Some(AgUiEvent::now_ms()),
                    });
                }
            }
            RunEvent::TextDelta { text } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                if !text.is_empty() {
                    self.streamed_any_text = true;
                }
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
                output,
            } => {
                self.ensure_started(&mut out);
                let content = output.unwrap_or_else(|| {
                    json!({
                        "toolName": tool_name,
                        "isError": is_error,
                        "durationMs": duration_ms
                    })
                    .to_string()
                });
                out.push(AgUiEvent::ToolCallResult {
                    message_id: format!("tool_msg_{}", Uuid::new_v4()),
                    tool_call_id: call_id,
                    content,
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
                self.close_all_child_text_messages(&mut out);
                self.last_approval = Some(json!({
                    "checkpointId": checkpoint_id,
                    "toolName": tool_name,
                    "capability": capability,
                    "summary": summary,
                    "diffPreview": diff_preview,
                    "options": ["approve_once", "approve_session", "deny"]
                }));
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
                    // #93: Isolate concurrent child text deltas under a per-child `messageId`.
                    RunEvent::TextDelta { text } => {
                        self.close_thinking(&mut out);
                        self.close_text_message(&mut out);
                        if !text.is_empty() {
                            self.streamed_any_text = true;
                        }
                        let mid = match self.child_message_ids.get(&child_agent_id) {
                            Some(id) => id.clone(),
                            None => {
                                let new_id = format!("msg_{}_{}", child_agent_id, Uuid::new_v4());
                                self.child_message_ids
                                    .insert(child_agent_id.clone(), new_id.clone());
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
                        let parent_msg = self.child_message_ids.get(&child_agent_id).cloned();
                        self.close_child_text_message(&child_agent_id, &mut out);
                        let args_str = serde_json::to_string(&args_redacted)
                            .unwrap_or_else(|_| "{}".to_string());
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
                    RunEvent::RunCompleted { .. } => {
                        self.close_child_text_message(&child_agent_id, &mut out);
                        out.push(AgUiEvent::StepFinished {
                            step_name: child_agent_id,
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                    // #92: Suppress child lifecycle termination / child ApprovalRequired events so
                    // ONLY the root Team/Agent emits the resumable HITL interrupt & terminal RUN_FINISHED!
                    RunEvent::ApprovalRequired { .. } => {}
                    RunEvent::RunPaused { .. } => {
                        self.close_child_text_message(&child_agent_id, &mut out);
                        out.push(AgUiEvent::StepFinished {
                            step_name: child_agent_id,
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
                    }
                    RunEvent::RunFailed {
                        error_code,
                        safe_message,
                    } => {
                        self.close_child_text_message(&child_agent_id, &mut out);
                        out.push(AgUiEvent::Custom {
                            name: "rago.subagent_error".to_string(),
                            value: json!({
                                "childAgentId": child_agent_id,
                                "errorCode": error_code,
                                "message": safe_message
                            }),
                            timestamp: Some(AgUiEvent::now_ms()),
                        });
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
                self.close_all_child_text_messages(&mut out);
                self.finished = true;
                let interrupt_payload = self
                    .last_approval
                    .take()
                    .unwrap_or_else(|| json!({ "checkpointId": checkpoint_id }));
                out.push(AgUiEvent::RunFinished {
                    thread_id: self.thread_id.clone(),
                    run_id: self.run_id.clone(),
                    result: Some(json!({
                        "status": "paused_approval_required",
                        "checkpointId": checkpoint_id
                    })),
                    outcome: Some(AgUiRunOutcome::Interrupt {
                        interrupts: vec![AgUiInterrupt {
                            message: interrupt_payload
                                .get("summary")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            id: checkpoint_id,
                            reason: "approval_required".to_string(),
                            tool_call_id: None,
                            metadata: Some(interrupt_payload),
                        }],
                    }),
                    timestamp: Some(AgUiEvent::now_ms()),
                });
            }
            RunEvent::RunCompleted { output } => {
                self.ensure_started(&mut out);
                self.close_thinking(&mut out);
                self.close_all_child_text_messages(&mut out);
                // #91: Only emit fallback text if NO text deltas were streamed during this run!
                if !self.streamed_any_text && !output.text.is_empty() {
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
                if let Some(level) = output
                    .metadata
                    .get("rago.data_classification")
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .and_then(|v| rago_core::DataClassification::try_from(v).ok())
                {
                    out.push(AgUiEvent::data_classification(level));
                }
                self.finished = true;
                let pending_frontend = output.pending_frontend_tool_calls();
                let mut result_obj = json!({
                    "status": if pending_frontend.is_empty() { "completed" } else { "awaiting_frontend_tools" },
                    "usage": output.usage
                });
                if let Some(obj) = result_obj.as_object_mut() {
                    if let Some(fr) = output.finish_reason() {
                        obj.insert("finishReason".to_string(), json!(fr));
                    }
                    if !pending_frontend.is_empty() {
                        obj.insert("pendingToolCalls".to_string(), json!(pending_frontend));
                    }
                }
                out.push(AgUiEvent::RunFinished {
                    thread_id: self.thread_id.clone(),
                    run_id: self.run_id.clone(),
                    result: Some(result_obj),
                    outcome: Some(AgUiRunOutcome::Success),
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
                self.close_all_child_text_messages(&mut out);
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
            self.close_all_child_text_messages(&mut out);
            self.finished = true;
            out.push(AgUiEvent::RunFinished {
                thread_id: self.thread_id.clone(),
                run_id: self.run_id.clone(),
                result: None,
                outcome: Some(AgUiRunOutcome::Success),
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
    input_stream: BoxStream<'static, Result<RunEvent, RagoError>>,
) -> BoxStream<'static, AgUiEvent> {
    translate_run_stream_with_mode(
        thread_id,
        run_id,
        initial_state,
        input_stream,
        ReasoningEventMode::default(),
    )
}

/// Converts a `rago_core::RunEvent` stream into an AG-UI 1.0 stream with explicit `ReasoningEventMode`.
pub fn translate_run_stream_with_mode(
    thread_id: String,
    run_id: String,
    initial_state: Option<Value>,
    mut input_stream: BoxStream<'static, Result<RunEvent, RagoError>>,
    reasoning_mode: ReasoningEventMode,
) -> BoxStream<'static, AgUiEvent> {
    let (tx, rx) = tokio::sync::mpsc::channel::<AgUiEvent>(64);
    tokio::spawn(async move {
        let mut translator =
            AgUiEventTranslator::new(&thread_id, &run_id).with_reasoning_mode(reasoning_mode);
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
