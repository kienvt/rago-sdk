#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod chunker;
pub mod coalescer;
pub mod error;
pub mod guard;
pub mod host;
pub mod plugin;

pub use chunker::split_platform_message;
pub use coalescer::{DeltaCoalescer, DeltaCoalescerConfig};
pub use error::GatewayError;
pub use guard::{GatewayPolicy, IdempotencyCache, RateLimiter};
pub use host::{
    ChatSessionStats, GatewayHost, GatewayRuntime, GatewayStateStore, InMemoryGatewayStateStore,
    PendingApprovalBinding, SessionMapper, StorageBackedGatewayStateStore,
};
pub use plugin::{
    ApprovalPrompt, ChannelTarget, GatewayPlugin, InboundApproval, InboundAttachment, InboundEvent,
    InboundMessage, InboundSink, OutboundDelta,
};

// Re-export core & security types so standalone external GatewayPlugin crates only depend on `rago-gateway-sdk`.
pub use rago_core::{
    DataClassification, Principal, RagoError, RunOutput, TaintLevel, TokenUsage, ToolCapability,
};
pub use rago_security::ApprovalDecision;
