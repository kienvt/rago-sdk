#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago AI Platform Control Plane (`rago-server`).
//!
//! Built on `axum 0.8`, `utoipa 6` (OpenAPI), `arc-swap` + `notify` (hot-reloadable `AgentSpec`),
//! `tracing-opentelemetry` (OTLP), multi-tenant auth, SSE run streaming, HITL approvals,
//! Right-to-Erasure (`DELETE /v1/subjects/{id}`), and HMAC-verified Polyglot Gateway Webhook Bridge.

pub mod auth;
pub mod config;
pub mod openapi;
pub mod registry;
pub mod routes;
pub mod telemetry;

pub use auth::{ApiKeyPrincipal, OwnerOrAdminAuthorizer, ServerAuth, ServerAuthorizer};
pub use config::{
    EnterpriseModulesToggle, GatewayBridgeConfig, GovVnModulesToggle, OtlpConfig, PlatformConfig,
    ServerApiKeyConfig, ServerConfig, ToolsConfig,
};
pub use openapi::ApiDoc;
pub use registry::{AgentBuilderFn, AgentRegistry, RegisteredAgent};
pub use routes::{
    AgentSummary, ApiError, AppState, ApproveDecisionDto, ApproveRunRequest, CreateRunRequest,
    CreateRunResponse, ErasureResponse, ErrorBody, GatewayApprovalRequest, GatewayWebhookRequest,
    HealthResponse, build_router, sign_gateway_payload, sign_gateway_payload_v2,
};
pub use telemetry::{TelemetryGuard, init_telemetry};
