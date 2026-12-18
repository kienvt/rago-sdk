use rago_core::RagoError;
use thiserror::Error;

/// Structured, secret-free error type for `rago-gateway-sdk` and external `GatewayPlugin` crates.
#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("gateway channel '{0}' is not registered")]
    ChannelNotFound(String),

    #[error("sender is not authorized on gateway channel '{0}'")]
    UnauthorizedSender(String),

    #[error("rate limit exceeded for chat '{chat_id}' on channel '{channel_id}'")]
    RateLimited { channel_id: String, chat_id: String },

    #[error("duplicate inbound event '{0}' ignored")]
    DuplicateEvent(String),

    #[error("cross-channel or cross-chat HITL approval denied for checkpoint '{0}'")]
    CrossChannelApprovalDenied(String),

    #[error("invalid approval request: {0}")]
    InvalidApproval(String),

    #[error("gateway transport error: {0}")]
    Transport(String),

    #[error("gateway authentication failed: {0}")]
    AuthFailed(String),

    #[error("gateway serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("runtime error: {0}")]
    Runtime(#[from] RagoError),

    #[error("gateway channel closed")]
    Closed,
}
