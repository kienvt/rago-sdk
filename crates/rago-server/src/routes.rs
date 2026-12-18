use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::stream::{BoxStream, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use rago_core::{
    AgentSpec, AuditExporter, Member, NoOpAuditExporter, RagoError, RunContext, RunEvent, RunInput,
    Storage,
};
#[cfg(not(feature = "gov-vn"))]
use rago_core::{AuditRecord, ErasureReport};
use rago_knowledge::VectorStore;
use rago_security::ApprovalDecision;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use tokio::sync::{RwLock, broadcast};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use utoipa::{OpenApi, ToSchema};
use uuid::Uuid;

use crate::auth::ServerAuth;
use crate::config::GatewayBridgeConfig;
use crate::openapi::ApiDoc;
use crate::registry::AgentRegistry;

type HmacSha256 = Hmac<Sha256>;

/// Shared state for the `rago-server` Axum control plane.
#[derive(Clone)]
pub struct AppState {
    pub registry: AgentRegistry,
    pub storage: Arc<dyn Storage>,
    pub vector_store: Option<Arc<dyn VectorStore>>,
    pub audit_exporter: Arc<dyn AuditExporter>,
    pub auth: ServerAuth,
    pub gateway_bridge: GatewayBridgeConfig,
    pub profile: String,
    runs: Arc<RwLock<BTreeMap<String, ActiveRunHandle>>>,
}

#[derive(Clone)]
struct ActiveRunHandle {
    agent_id: String,
    tenant_id: String,
    history: Arc<RwLock<Vec<RunEvent>>>,
    tx: broadcast::Sender<RunEvent>,
}

impl AppState {
    pub fn new(registry: AgentRegistry, storage: Arc<dyn Storage>) -> Self {
        Self {
            registry,
            storage,
            vector_store: None,
            audit_exporter: Arc::new(NoOpAuditExporter),
            auth: ServerAuth::disabled(),
            gateway_bridge: GatewayBridgeConfig::default(),
            profile: "standard".to_string(),
            runs: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn with_vector_store(mut self, store: Arc<dyn VectorStore>) -> Self {
        self.vector_store = Some(store);
        self
    }

    pub fn with_audit_exporter(mut self, exporter: Arc<dyn AuditExporter>) -> Self {
        self.audit_exporter = exporter;
        self
    }

    pub fn with_auth(mut self, auth: ServerAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_gateway_bridge(mut self, cfg: GatewayBridgeConfig) -> Self {
        self.gateway_bridge = cfg;
        self
    }

    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = profile.into();
        self
    }
}

/// Safe HTTP API error wrapper — NEVER leaks upstream provider internals, headers, or secrets.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<RagoError> for ApiError {
    fn from(err: RagoError) -> Self {
        let status = match &err {
            RagoError::PolicyDenied(_) | RagoError::GuardianBlocked { .. } => StatusCode::FORBIDDEN,
            RagoError::InvalidSpec(_) | RagoError::InvalidToolArgs { .. } => {
                StatusCode::BAD_REQUEST
            }
            RagoError::ApprovalRequired { .. } => StatusCode::ACCEPTED,
            RagoError::BudgetExceeded(_) => StatusCode::TOO_MANY_REQUESTS,
            RagoError::ToolNotFound { .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            code: err.safe_code().to_string(),
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(ErrorBody {
            code: self.code,
            message: self.message,
        });
        (self.status, body).into_response()
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub profile: String,
    pub agents_loaded: usize,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub brand_name: String,
    pub provider: String,
    pub model_id: String,
    pub strict_grounded: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateRunRequest {
    pub agent_id: String,
    pub message: String,
    #[serde(default)]
    pub session_id: Option<String>,
    /// When `true`, starts the run in the background so callers can subscribe via `GET /v1/runs/{id}/stream`.
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CreateRunResponse {
    pub run_id: String,
    pub session_id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApproveDecisionDto {
    ApproveOnce,
    ApproveSession,
    Deny,
}

impl From<ApproveDecisionDto> for ApprovalDecision {
    fn from(value: ApproveDecisionDto) -> Self {
        match value {
            ApproveDecisionDto::ApproveOnce => ApprovalDecision::ApproveOnce,
            ApproveDecisionDto::ApproveSession => ApprovalDecision::ApproveSession,
            ApproveDecisionDto::Deny => ApprovalDecision::Deny,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ApproveRunRequest {
    pub checkpoint_id: String,
    pub decision: ApproveDecisionDto,
    #[serde(default)]
    pub feedback: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ErasureResponse {
    pub tenant_id: String,
    pub subject_hash: String,
    pub messages_deleted: u64,
    pub checkpoints_deleted: u64,
    pub memories_deleted: u64,
    pub vectors_deleted: u64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GatewayWebhookRequest {
    pub agent_id: String,
    pub external_chat_id: String,
    pub external_user_id: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GatewayApprovalRequest {
    pub agent_id: String,
    pub checkpoint_id: String,
    pub decision: ApproveDecisionDto,
    #[serde(default)]
    pub feedback: Option<String>,
}

/// Constructs the complete `rago-server` Axum `Router` with REST, SSE, OpenAPI,
/// Right-to-Erasure, and Polyglot External Gateway Webhook Bridge endpoints.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/openapi.json", get(openapi_json))
        .route("/v1/agents", get(list_agents).post(upsert_agent))
        .route("/v1/runs", post(create_run))
        .route("/v1/runs/{id}/stream", get(stream_run))
        .route("/v1/runs/{id}/approve", post(approve_run))
        .route("/v1/subjects/{id}", delete(erase_subject))
        .route(
            "/v1/gateways/{channel_id}/webhook",
            post(gateway_webhook_bridge),
        )
        .route(
            "/v1/gateways/{channel_id}/approval",
            post(gateway_approval_bridge),
        )
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[utoipa::path(
    get,
    path = "/healthz",
    responses((status = 200, description = "Service is healthy", body = HealthResponse))
)]
pub(crate) async fn healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        profile: state.profile,
        agents_loaded: state.registry.list_specs().len(),
    })
}

#[utoipa::path(
    get,
    path = "/readyz",
    responses((status = 200, description = "Service is ready", body = HealthResponse))
)]
pub(crate) async fn readyz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ready".to_string(),
        profile: state.profile,
        agents_loaded: state.registry.list_specs().len(),
    })
}

async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

#[utoipa::path(
    get,
    path = "/v1/agents",
    responses((status = 200, description = "List registered agents", body = [AgentSummary]))
)]
pub(crate) async fn list_agents(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AgentSummary>>, ApiError> {
    let _principal = authenticate_or_401(&state.auth, &headers)?;
    let list = state
        .registry
        .list_specs()
        .into_iter()
        .map(|s| AgentSummary {
            id: s.id,
            name: s.name,
            brand_name: s.brand_name,
            provider: s.model.provider,
            model_id: s.model.model_id,
            strict_grounded: s.strict_grounded,
        })
        .collect();
    Ok(Json(list))
}

#[utoipa::path(
    post,
    path = "/v1/agents",
    request_body = serde_json::Value,
    responses((status = 200, description = "Registered/updated AgentSpec", body = AgentSummary))
)]
pub(crate) async fn upsert_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_spec): Json<serde_json::Value>,
) -> Result<Json<AgentSummary>, ApiError> {
    let _principal = authenticate_or_401(&state.auth, &headers)?;
    let spec: AgentSpec = serde_json::from_value(raw_spec)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, "INVALID_SPEC", e.to_string()))?;
    let stored = state.registry.upsert_spec(spec)?;
    Ok(Json(AgentSummary {
        id: stored.id,
        name: stored.name,
        brand_name: stored.brand_name,
        provider: stored.model.provider,
        model_id: stored.model.model_id,
        strict_grounded: stored.strict_grounded,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/runs",
    request_body = CreateRunRequest,
    responses(
        (status = 200, description = "Run completed, paused for HITL, or started for SSE", body = CreateRunResponse),
        (status = 401, description = "Unauthorized", body = ErrorBody),
        (status = 404, description = "Agent not found", body = ErrorBody)
    )
)]
pub(crate) async fn create_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateRunRequest>,
) -> Result<Json<CreateRunResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let registered = state.registry.get(&req.agent_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{}' not found", req.agent_id),
        )
    })?;

    let session_id = req
        .session_id
        .unwrap_or_else(|| format!("sess_{}", Uuid::new_v4()));
    let mut ctx = RunContext::new()
        .with_session_id(&session_id)
        .with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal.clone());
    let run_id = ctx.run_id.clone();

    let (tx, _) = broadcast::channel::<RunEvent>(128);
    let history = Arc::new(RwLock::new(Vec::new()));
    let handle = ActiveRunHandle {
        agent_id: req.agent_id.clone(),
        tenant_id: principal.tenant_id.clone(),
        history: Arc::clone(&history),
        tx: tx.clone(),
    };
    state.runs.write().await.insert(run_id.clone(), handle);

    let agent = Arc::clone(&registered.agent);
    let input = RunInput::new(req.message);

    if req.stream {
        let stream = agent.run_stream(ctx, input).await?;
        tokio::spawn(pump_run_stream(stream, history, tx));
        return Ok(Json(CreateRunResponse {
            stream_url: Some(format!("/v1/runs/{run_id}/stream")),
            run_id,
            session_id,
            status: "running".to_string(),
            text: None,
            checkpoint_id: None,
        }));
    }

    match agent.run(ctx, input).await {
        Ok(output) => {
            let evt = RunEvent::RunCompleted {
                output: output.clone(),
            };
            history.write().await.push(evt.clone());
            let _ = tx.send(evt);
            Ok(Json(CreateRunResponse {
                run_id,
                session_id,
                status: "completed".to_string(),
                text: Some(output.text),
                checkpoint_id: None,
                stream_url: None,
            }))
        }
        Err(RagoError::ApprovalRequired { checkpoint_id }) => {
            let evt = RunEvent::RunPaused {
                checkpoint_id: checkpoint_id.clone(),
            };
            history.write().await.push(evt.clone());
            let _ = tx.send(evt);
            let stream_url = format!("/v1/runs/{run_id}/stream");
            Ok(Json(CreateRunResponse {
                run_id,
                session_id,
                status: "paused_approval_required".to_string(),
                text: None,
                checkpoint_id: Some(checkpoint_id),
                stream_url: Some(stream_url),
            }))
        }
        Err(err) => Err(ApiError::from(err)),
    }
}

#[utoipa::path(
    get,
    path = "/v1/runs/{id}/stream",
    params(("id" = String, Path, description = "Run identifier")),
    responses((status = 200, description = "Server-Sent Events stream of RunEvent JSON payloads"))
)]
pub(crate) async fn stream_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Response, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let handle = state
        .runs
        .read()
        .await
        .get(&run_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "RUN_NOT_FOUND",
                format!("run '{run_id}' not found"),
            )
        })?;

    if state.auth.require_auth && handle.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot access run belonging to another tenant",
        ));
    }

    let snapshot = handle.history.read().await.clone();
    let already_terminal = snapshot.iter().any(is_terminal_event);
    let mut rx = handle.tx.subscribe();

    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(128);
    tokio::spawn(async move {
        for evt in snapshot {
            if let Ok(json_str) = serde_json::to_string(&evt) {
                let sse_evt = Event::default().event("rago_event").data(json_str);
                if out_tx.send(Ok(sse_evt)).await.is_err() {
                    return;
                }
            }
        }
        if already_terminal {
            return;
        }
        while let Ok(evt) = rx.recv().await {
            let terminal = is_terminal_event(&evt);
            if let Ok(json_str) = serde_json::to_string(&evt) {
                let sse_evt = Event::default().event("rago_event").data(json_str);
                if out_tx.send(Ok(sse_evt)).await.is_err() {
                    return;
                }
            }
            if terminal {
                break;
            }
        }
    });

    let stream = futures::stream::unfold(out_rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    })
    .boxed();

    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

#[utoipa::path(
    post,
    path = "/v1/runs/{id}/approve",
    params(("id" = String, Path, description = "Run identifier")),
    request_body = ApproveRunRequest,
    responses((status = 200, description = "Resumed run result", body = CreateRunResponse))
)]
pub(crate) async fn approve_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Json(req): Json<ApproveRunRequest>,
) -> Result<Json<CreateRunResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let handle = state
        .runs
        .read()
        .await
        .get(&run_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "RUN_NOT_FOUND",
                format!("run '{run_id}' not found"),
            )
        })?;
    if state.auth.require_auth && handle.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot approve run belonging to another tenant",
        ));
    }

    let registered = state.registry.get(&handle.agent_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{}' not found", handle.agent_id),
        )
    })?;

    let mut ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal);

    match registered
        .agent
        .resume_with_feedback(ctx, &req.checkpoint_id, req.decision.into(), req.feedback)
        .await
    {
        Ok(output) => Ok(Json(CreateRunResponse {
            run_id: output.run_id,
            session_id: String::new(),
            status: "completed".to_string(),
            text: Some(output.text),
            checkpoint_id: None,
            stream_url: None,
        })),
        Err(RagoError::ApprovalRequired { checkpoint_id }) => Ok(Json(CreateRunResponse {
            run_id,
            session_id: String::new(),
            status: "paused_approval_required".to_string(),
            text: None,
            checkpoint_id: Some(checkpoint_id),
            stream_url: None,
        })),
        Err(err) => Err(ApiError::from(err)),
    }
}

#[utoipa::path(
    delete,
    path = "/v1/subjects/{id}",
    params(("id" = String, Path, description = "Data subject identifier to erase (Right-to-Erasure)")),
    responses((status = 200, description = "Subject data erased across Storage and VectorStore", body = ErasureResponse))
)]
pub(crate) async fn erase_subject(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(subject_id): Path<String>,
) -> Result<Json<ErasureResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let tenant_id = principal.tenant_id;

    #[cfg(feature = "gov-vn")]
    {
        let svc = rago_gov_vn::RightToErasureService::new(
            Arc::clone(&state.storage),
            state.vector_store.clone(),
            Arc::clone(&state.audit_exporter),
        );
        let (report, cert) = svc.erase_subject(&tenant_id, &subject_id).await?;
        Ok(Json(ErasureResponse {
            tenant_id,
            subject_hash: cert.subject_hash,
            messages_deleted: report.messages_deleted,
            checkpoints_deleted: report.checkpoints_deleted,
            memories_deleted: report.memories_deleted,
            vectors_deleted: report.vectors_deleted,
        }))
    }

    #[cfg(not(feature = "gov-vn"))]
    {
        let mut report: ErasureReport =
            state.storage.erase_subject(&tenant_id, &subject_id).await?;
        if let Some(vs) = &state.vector_store {
            report.vectors_deleted = vs.delete_by_subject(&tenant_id, &subject_id).await?;
        }

        let subject_hash = blake3::hash(format!("{tenant_id}:{subject_id}").as_bytes())
            .to_hex()
            .to_string();

        let mut audit = AuditRecord::new(
            &tenant_id,
            format!("erase_{}", Uuid::new_v4()),
            &principal.subject_id,
            "right_to_erasure",
            "completed",
        );
        audit.details = BTreeMap::from([
            ("subject_hash".to_string(), json!(subject_hash)),
            (
                "messages_deleted".to_string(),
                json!(report.messages_deleted),
            ),
            (
                "checkpoints_deleted".to_string(),
                json!(report.checkpoints_deleted),
            ),
            (
                "memories_deleted".to_string(),
                json!(report.memories_deleted),
            ),
            ("vectors_deleted".to_string(), json!(report.vectors_deleted)),
        ]);
        state.storage.append_audit(&audit).await?;
        state.audit_exporter.export(&audit).await?;

        Ok(Json(ErasureResponse {
            tenant_id,
            subject_hash,
            messages_deleted: report.messages_deleted,
            checkpoints_deleted: report.checkpoints_deleted,
            memories_deleted: report.memories_deleted,
            vectors_deleted: report.vectors_deleted,
        }))
    }
}

/// Polyglot External Gateway Webhook Bridge: verifies HMAC-SHA256 signature (`X-Rago-Signature`)
/// and executes the target agent with deterministic `(channel_id, external_chat_id)` session isolation.
#[utoipa::path(
    post,
    path = "/v1/gateways/{channel_id}/webhook",
    params(("channel_id" = String, Path, description = "External gateway channel identifier")),
    request_body = GatewayWebhookRequest,
    responses((status = 200, description = "Gateway turn response", body = CreateRunResponse))
)]
pub(crate) async fn gateway_webhook_bridge(
    State(state): State<AppState>,
    Path(channel_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<CreateRunResponse>, ApiError> {
    verify_gateway_hmac(&state.gateway_bridge, &channel_id, &headers, &body)?;
    let req: GatewayWebhookRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, "INVALID_PAYLOAD", e.to_string()))?;

    let registered = state.registry.get(&req.agent_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{}' not found", req.agent_id),
        )
    })?;

    let session_id = format!("gw:{}:{}", channel_id, req.external_chat_id);
    let mut ctx = RunContext::new()
        .with_session_id(&session_id)
        .with_tenant_id(&channel_id);
    ctx.metadata.insert(
        "rago.gateway.user_id".to_string(),
        json!(req.external_user_id),
    );
    let run_id = ctx.run_id.clone();

    match registered.agent.run(ctx, RunInput::new(req.text)).await {
        Ok(out) => Ok(Json(CreateRunResponse {
            run_id,
            session_id,
            status: "completed".to_string(),
            text: Some(out.text),
            checkpoint_id: None,
            stream_url: None,
        })),
        Err(RagoError::ApprovalRequired { checkpoint_id }) => Ok(Json(CreateRunResponse {
            run_id,
            session_id,
            status: "paused_approval_required".to_string(),
            text: None,
            checkpoint_id: Some(checkpoint_id),
            stream_url: None,
        })),
        Err(err) => Err(ApiError::from(err)),
    }
}

#[utoipa::path(
    post,
    path = "/v1/gateways/{channel_id}/approval",
    params(("channel_id" = String, Path, description = "External gateway channel identifier")),
    request_body = GatewayApprovalRequest,
    responses((status = 200, description = "Gateway approval resume response", body = CreateRunResponse))
)]
pub(crate) async fn gateway_approval_bridge(
    State(state): State<AppState>,
    Path(channel_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<CreateRunResponse>, ApiError> {
    verify_gateway_hmac(&state.gateway_bridge, &channel_id, &headers, &body)?;
    let req: GatewayApprovalRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, "INVALID_PAYLOAD", e.to_string()))?;

    let registered = state.registry.get(&req.agent_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{}' not found", req.agent_id),
        )
    })?;

    let ctx = RunContext::new().with_tenant_id(&channel_id);
    let output = registered
        .agent
        .resume_with_feedback(ctx, &req.checkpoint_id, req.decision.into(), req.feedback)
        .await?;

    Ok(Json(CreateRunResponse {
        run_id: output.run_id,
        session_id: String::new(),
        status: "completed".to_string(),
        text: Some(output.text),
        checkpoint_id: None,
        stream_url: None,
    }))
}

/// Computes hex-encoded HMAC-SHA256 signature for external gateway bridge payloads.
pub fn sign_gateway_payload(secret: &str, payload: &[u8]) -> Result<String, RagoError> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| RagoError::Internal("invalid HMAC secret key".to_string()))?;
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

fn verify_gateway_hmac(
    cfg: &GatewayBridgeConfig,
    channel_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), ApiError> {
    let Some(secret) = cfg.channel_secrets.get(channel_id) else {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "GATEWAY_CHANNEL_UNREGISTERED",
            format!("gateway channel '{channel_id}' has no registered HMAC secret"),
        ));
    };
    let sig_hex = headers
        .get("x-rago-signature")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "MISSING_SIGNATURE",
                "missing X-Rago-Signature header",
            )
        })?;
    let provided = hex::decode(sig_hex).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_SIGNATURE",
            "malformed hex signature",
        )
    })?;

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "HMAC_ERROR",
            "failed initializing HMAC verifier",
        )
    })?;
    mac.update(body);
    mac.verify_slice(&provided).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_SIGNATURE",
            "gateway HMAC signature verification failed",
        )
    })
}

fn authenticate_or_401(
    auth: &ServerAuth,
    headers: &HeaderMap,
) -> Result<rago_core::Principal, ApiError> {
    auth.authenticate_headers(headers)
        .map_err(|e| ApiError::new(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", e.to_string()))
}

fn is_terminal_event(evt: &RunEvent) -> bool {
    matches!(
        evt,
        RunEvent::RunCompleted { .. } | RunEvent::RunPaused { .. } | RunEvent::RunFailed { .. }
    )
}

async fn pump_run_stream(
    mut stream: BoxStream<'static, Result<RunEvent, RagoError>>,
    history: Arc<RwLock<Vec<RunEvent>>>,
    tx: broadcast::Sender<RunEvent>,
) {
    while let Some(item) = stream.next().await {
        match item {
            Ok(evt) => {
                history.write().await.push(evt.clone());
                let _ = tx.send(evt);
            }
            Err(err) => {
                let fail = RunEvent::RunFailed {
                    error_code: err.safe_code().to_string(),
                    safe_message: err.to_string(),
                };
                history.write().await.push(fail.clone());
                let _ = tx.send(fail);
                break;
            }
        }
    }
}
