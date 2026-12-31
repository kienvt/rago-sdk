#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago AG-UI 1.0 Protocol Adapter (`rago-agui`).
//!
//! Transport-agnostic, CopilotKit-compatible Agent-User Interaction (AG-UI) protocol layer
//! wrapping any `rago_core::Member` (`Agent`, `Team`, `Nested Team`) or dynamic `AgUiTargetResolver`.

pub mod adapter;
pub mod events;
pub mod types;

pub use adapter::{
    AgUiAdapter, AgUiEventTranslator, AgUiTargetResolver, FrontendToolProxy, StaticMemberResolver,
    agui_input_to_rago, agui_input_to_rago_input, translate_run_stream,
    translate_run_stream_with_mode,
};
pub use events::{
    AgUiEvent, AgUiInterrupt, AgUiRunOutcome, ReasoningEventMode, encode_sse_data, parse_sse_data,
};
pub use types::{
    AgUiContext, AgUiInputContent, AgUiMediaSource, AgUiMessage, AgUiMessageContent, AgUiResume,
    AgUiResumeStatus, AgUiRole, AgUiTool, AgUiToolCall, AgUiToolFunction, JsonPatchOp,
    RunAgentInput, compute_json_patch,
};
