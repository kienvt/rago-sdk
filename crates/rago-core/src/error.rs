use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Scrubbed, vendor-neutral error codes returned by LLM providers.
/// Never include raw vendor names, model names, HTTP response bodies, or headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorCode {
    AuthFailed,
    RateLimited,
    InvalidRequest,
    /// The conversation no longer fits the model's context window (#134).
    ContextLengthExceeded,
    UpstreamUnavailable,
    Timeout,
    StreamInterrupted,
    InvalidResponse,
    UnsupportedProvider,
    AirGappedViolation,
}

/// Core error type shared across all Rago SDK crates.
#[derive(Debug, Error)]
pub enum RagoError {
    #[error("provider error ({code:?}): {message}")]
    Provider {
        code: ProviderErrorCode,
        message: String,
    },

    #[error("invalid specification: {0}")]
    InvalidSpec(String),

    #[error("invalid tool arguments for '{tool}': {reason}")]
    InvalidToolArgs { tool: String, reason: String },

    #[error("tool '{tool}' failed: {reason}")]
    ToolExecution { tool: String, reason: String },

    #[error("tool '{tool}' timed out after {timeout_secs}s")]
    ToolTimeout { tool: String, timeout_secs: u64 },

    #[error("tool '{tool}' not found")]
    ToolNotFound { tool: String },

    #[error("policy denied action: {0}")]
    PolicyDenied(String),

    #[error("human approval required (checkpoint: {checkpoint_id})")]
    ApprovalRequired { checkpoint_id: String },

    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),

    #[error("guardian blocked content (code: {reason_code})")]
    GuardianBlocked { reason_code: String },

    #[error("compliance violation: {0}")]
    ComplianceViolation(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl RagoError {
    pub fn provider(code: ProviderErrorCode, message: impl Into<String>) -> Self {
        Self::Provider {
            code,
            message: message.into(),
        }
    }

    pub fn safe_code(&self) -> &'static str {
        match self {
            Self::Provider { .. } => "provider_error",
            Self::InvalidSpec(_) => "invalid_spec",
            Self::InvalidToolArgs { .. } => "invalid_tool_args",
            Self::ToolExecution { .. } => "tool_execution_error",
            Self::ToolTimeout { .. } => "tool_timeout",
            Self::ToolNotFound { .. } => "tool_not_found",
            Self::PolicyDenied(_) => "policy_denied",
            Self::ApprovalRequired { .. } => "approval_required",
            Self::BudgetExceeded(_) => "budget_exceeded",
            Self::GuardianBlocked { .. } => "guardian_blocked",
            Self::ComplianceViolation(_) => "compliance_violation",
            Self::Storage(_) => "storage_error",
            Self::Cancelled => "cancelled",
            Self::Serialization(_) => "serialization_error",
            Self::Internal(_) => "internal_error",
        }
    }
}

impl From<serde_json::Error> for RagoError {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}

impl From<serde_yaml_ng::Error> for RagoError {
    fn from(err: serde_yaml_ng::Error) -> Self {
        Self::InvalidSpec(err.to_string())
    }
}
