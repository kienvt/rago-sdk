use serde::{Deserialize, Serialize};

use crate::types::{RunOutput, TokenUsage, ToolCapability};

/// Unified streaming event emitted by Single Agent, Nested Team, and Workflow engines.
/// Consumed identically by CLI, TUI (`rago-tui`), REST SSE (`rago-server`), and GatewayHost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunEvent {
    RunStarted {
        run_id: String,
        session_id: String,
        agent_id: String,
    },
    ThinkingDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolCallRequested {
        call_id: String,
        tool_name: String,
        args_redacted: serde_json::Value,
    },
    ToolProgress {
        call_id: String,
        tool_name: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<f32>,
    },
    ToolCallCompleted {
        call_id: String,
        tool_name: String,
        is_error: bool,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    ApprovalRequired {
        checkpoint_id: String,
        tool_name: String,
        capability: ToolCapability,
        summary: String,
        diff_preview: Option<String>,
    },
    SubAgentEvent {
        parent_run_id: String,
        child_agent_id: String,
        event: Box<RunEvent>,
    },
    GuardianIntervention {
        kind: String,
        action: String,
        reason_code: String,
    },
    UsageUpdated {
        usage: TokenUsage,
        estimated_cost_usd: f64,
    },
    RunPaused {
        checkpoint_id: String,
    },
    RunCompleted {
        output: RunOutput,
    },
    RunFailed {
        error_code: String,
        safe_message: String,
    },
}
