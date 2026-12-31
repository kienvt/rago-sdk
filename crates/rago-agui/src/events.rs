use chrono::Utc;
use rago_core::{DataClassification, RagoError, ToolCapability};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::types::{AgUiMessage, JsonPatchOp};

/// Controls which AG-UI wire event family is emitted for `RunEvent::ThinkingDelta`.
/// Latest AG-UI / CopilotKit clients subscribe to `REASONING_*` (default), while legacy
/// clients subscribe to `THINKING_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEventMode {
    #[default]
    Reasoning,
    Thinking,
    Both,
    /// Sends no reasoning at all, for channels end users can read (#136).
    Hidden,
}

/// One AG-UI 1.0 `Interrupt`: a question the run stopped on, answered through
/// `RunAgentInput.resume[]` by `id` (#94, #117).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiInterrupt {
    pub id: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

/// AG-UI 1.0 `RunFinishedOutcome`, discriminated by `"type"` (#117).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AgUiRunOutcome {
    Success,
    Interrupt { interrupts: Vec<AgUiInterrupt> },
    Cancelled,
}

/// Official AG-UI 1.0 streaming event wire schema (`SCREAMING_SNAKE_CASE` discriminator `"type"`
/// and `camelCase` fields), drop-in compatible with CopilotKit (`@ag-ui/client`) and Flutter/Mobile SSE clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AgUiEvent {
    RunStarted {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    RunFinished {
        #[serde(rename = "threadId")]
        thread_id: String,
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        /// AG-UI 1.0 run outcome (`{"type":"success"}`, or `{"type":"interrupt","interrupts":[…]}`
        /// on HITL pause, #94, #117).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<AgUiRunOutcome>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    RunError {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    StepStarted {
        #[serde(rename = "stepName")]
        step_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    StepFinished {
        #[serde(rename = "stepName")]
        step_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ThinkingStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ThinkingTextMessageStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ThinkingTextMessageContent {
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ThinkingTextMessageEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ThinkingEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ReasoningStart {
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ReasoningMessageStart {
        #[serde(rename = "messageId")]
        message_id: String,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ReasoningMessageContent {
        #[serde(rename = "messageId")]
        message_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ReasoningMessageEnd {
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ReasoningEnd {
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    TextMessageStart {
        #[serde(rename = "messageId")]
        message_id: String,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    TextMessageContent {
        #[serde(rename = "messageId")]
        message_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    TextMessageEnd {
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ToolCallStart {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolCallName")]
        tool_call_name: String,
        #[serde(
            rename = "parentMessageId",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        parent_message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ToolCallArgs {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ToolCallEnd {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    ToolCallResult {
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        content: String,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    StateSnapshot {
        snapshot: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    StateDelta {
        delta: Vec<JsonPatchOp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    MessagesSnapshot {
        messages: Vec<AgUiMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
    Custom {
        name: String,
        value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<i64>,
    },
}

impl AgUiEvent {
    pub fn now_ms() -> i64 {
        Utc::now().timestamp_millis()
    }

    /// Declarative Human-in-the-Loop approval interrupt event for CopilotKit `useHumanInTheLoop`
    /// or GovAgent Studio approval modal.
    pub fn hitl_approval_interrupt(
        checkpoint_id: impl Into<String>,
        tool_name: impl Into<String>,
        capability: ToolCapability,
        summary: impl Into<String>,
        diff_preview: Option<String>,
    ) -> Self {
        Self::Custom {
            name: "rago.hitl_approval".to_string(),
            value: json!({
                "checkpointId": checkpoint_id.into(),
                "toolName": tool_name.into(),
                "capability": capability,
                "summary": summary.into(),
                "diffPreview": diff_preview,
                "options": ["approve_once", "approve_session", "deny"]
            }),
            timestamp: Some(Self::now_ms()),
        }
    }

    /// Grounded RAG/Graph citation anchor event for rendering citation cards safely on UI.
    pub fn rag_citations(citations: Vec<Value>) -> Self {
        Self::Custom {
            name: "rago.citations".to_string(),
            value: json!({ "citations": citations }),
            timestamp: Some(Self::now_ms()),
        }
    }

    /// Data classification High-Water Mark badge event (Gov-VN / Enterprise DLP).
    pub fn data_classification(level: DataClassification) -> Self {
        Self::Custom {
            name: "rago.classification".to_string(),
            value: json!({ "level": u8::from(level) }),
            timestamp: Some(Self::now_ms()),
        }
    }

    /// Safe declarative Generative UI card (A2UI-compatible JSON spec — never executable JS).
    pub fn ui_card(component: impl Into<String>, title: impl Into<String>, props: Value) -> Self {
        Self::Custom {
            name: "rago.ui_card".to_string(),
            value: json!({
                "component": component.into(),
                "title": title.into(),
                "props": props
            }),
            timestamp: Some(Self::now_ms()),
        }
    }
}

/// Formats an `AgUiEvent` as a single standard SSE frame (`data: {...}\n\n`).
pub fn encode_sse_data(event: &AgUiEvent) -> Result<String, RagoError> {
    let json_str = serde_json::to_string(event)?;
    Ok(format!("data: {json_str}\n\n"))
}

/// Parses a single SSE `data: ...` line back into an `AgUiEvent`.
pub fn parse_sse_data(line: &str) -> Result<AgUiEvent, RagoError> {
    let trimmed = line.trim();
    let payload = trimmed
        .strip_prefix("data:")
        .map(str::trim)
        .unwrap_or(trimmed);
    serde_json::from_str(payload).map_err(RagoError::from)
}
