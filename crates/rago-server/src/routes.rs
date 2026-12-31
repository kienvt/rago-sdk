use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::stream::{BoxStream, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use rago_agui::{AgUiAdapter, AgUiEvent, AgUiRunOutcome, AgUiTargetResolver, RunAgentInput};
use rago_core::{
    AgentSpec, AuditExporter, KnowledgeQuery, Member, Message, NoOpAuditExporter, Principal,
    RagoError, RunContext, RunEvent, RunInput, RunQuery, RunRecord, Storage,
};
#[cfg(not(feature = "gov-vn"))]
use rago_core::{AuditRecord, ErasureReport};
use rago_knowledge::{
    Document, GraphQueryMode, GraphQueryRequest, KnowledgeBase, KnowledgeEngine, RetrievalMode,
    VectorStore, scope_doc_id_for_tenant, unscope_doc_id_for_tenant,
};
use rago_security::ApprovalDecision;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use tokio::sync::{RwLock, broadcast};
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use utoipa::{OpenApi, ToSchema};
use uuid::Uuid;

use crate::auth::{OwnerOrAdminAuthorizer, ServerAuth, ServerAuthorizer};
use crate::config::GatewayBridgeConfig;
use crate::openapi::ApiDoc;
use crate::registry::AgentRegistry;

type HmacSha256 = Hmac<Sha256>;

/// Default retention window for completed run handles in memory before eviction.
pub const DEFAULT_RUN_TTL: Duration = Duration::from_secs(15 * 60);
/// Default maximum number of completed run handles retained in memory.
pub const DEFAULT_MAX_RETAINED_RUNS: usize = 1024;

/// Shared state for the `rago-server` Axum control plane.
#[derive(Clone)]
pub struct AppState {
    pub registry: AgentRegistry,
    pub storage: Arc<dyn Storage>,
    pub vector_store: Option<Arc<dyn VectorStore>>,
    pub knowledge_base: Option<Arc<KnowledgeBase>>,
    pub knowledge_engine: Option<Arc<KnowledgeEngine>>,
    pub agui_adapter: Option<Arc<AgUiAdapter>>,
    pub default_agent_id: Option<String>,
    pub audit_exporter: Arc<dyn AuditExporter>,
    pub auth: ServerAuth,
    pub authorizer: Arc<dyn ServerAuthorizer>,
    pub gateway_bridge: GatewayBridgeConfig,
    pub profile: String,
    run_ttl: Duration,
    max_retained_runs: usize,
    runs: Arc<RwLock<BTreeMap<String, ActiveRunHandle>>>,
    /// Bounded nonce replay cache (`channel_id:nonce -> unix_ts`) protecting webhook endpoints (S18).
    webhook_nonces: Arc<RwLock<std::collections::HashMap<String, i64>>>,
}

#[derive(Clone)]
struct ActiveRunHandle {
    agent_id: String,
    session_id: String,
    tenant_id: String,
    subject_id: Option<String>,
    cancel: CancellationToken,
    created_at: Instant,
    completed_at: Arc<RwLock<Option<Instant>>>,
    history: Arc<RwLock<Vec<RunEvent>>>,
    tx: broadcast::Sender<RunEvent>,
}

impl AppState {
    pub fn new(registry: AgentRegistry, storage: Arc<dyn Storage>) -> Self {
        Self {
            registry,
            storage,
            vector_store: None,
            knowledge_base: None,
            knowledge_engine: None,
            agui_adapter: None,
            default_agent_id: None,
            audit_exporter: Arc::new(NoOpAuditExporter),
            auth: ServerAuth::disabled(),
            authorizer: Arc::new(OwnerOrAdminAuthorizer::default()),
            gateway_bridge: GatewayBridgeConfig::default(),
            profile: "standard".to_string(),
            run_ttl: DEFAULT_RUN_TTL,
            max_retained_runs: DEFAULT_MAX_RETAINED_RUNS,
            runs: Arc::new(RwLock::new(BTreeMap::new())),
            webhook_nonces: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    pub fn with_vector_store(mut self, store: Arc<dyn VectorStore>) -> Self {
        self.vector_store = Some(store);
        self
    }

    pub fn with_knowledge_base(mut self, kb: Arc<KnowledgeBase>) -> Self {
        self.knowledge_base = Some(kb);
        self
    }

    pub fn with_knowledge_engine(mut self, engine: Arc<KnowledgeEngine>) -> Self {
        self.knowledge_engine = Some(engine);
        self
    }

    /// Mounts a custom open `AgUiAdapter` (wrapping any single `Agent`, `Team`, or dynamic
    /// `AgUiTargetResolver`) onto `POST /v1/ag-ui` without coupling to `AgentRegistry`.
    pub fn with_agui_adapter(mut self, adapter: Arc<AgUiAdapter>) -> Self {
        self.agui_adapter = Some(adapter);
        self
    }

    /// Sets the default target agent ID used when `POST /v1/ag-ui` does not specify one explicitly.
    pub fn with_default_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.default_agent_id = Some(agent_id.into());
        self
    }

    pub fn with_run_ttl(mut self, ttl: Duration) -> Self {
        self.run_ttl = ttl;
        self
    }

    pub fn with_max_retained_runs(mut self, max_runs: usize) -> Self {
        self.max_retained_runs = max_runs.max(1);
        self
    }

    /// Whether a run of this session is executing in this process right now.
    async fn session_is_busy(&self, tenant_id: &str, session_id: &str) -> Result<bool, RagoError> {
        let mut candidates = Vec::new();
        for (run_id, handle) in self.runs.read().await.iter() {
            if handle.tenant_id == tenant_id
                && handle.session_id == session_id
                && handle.completed_at.read().await.is_none()
            {
                candidates.push(run_id.clone());
            }
        }
        for run_id in candidates {
            // A run waiting for approval has no handle activity but is not executing either.
            if self
                .storage
                .get_run(&run_id)
                .await?
                .is_none_or(|run| run.status == "running")
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Starts a background task that deletes conversations inactive for longer than `max_age`,
    /// checking once per `interval` (#147). Abort the returned handle to stop it.
    pub fn spawn_session_retention(
        &self,
        max_age: Duration,
        interval: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let storage = Arc::clone(&self.storage);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval.max(Duration::from_secs(1)));
            loop {
                ticker.tick().await;
                let Some(cutoff) = chrono::Duration::from_std(max_age)
                    .ok()
                    .and_then(|age| chrono::Utc::now().checked_sub_signed(age))
                else {
                    return;
                };
                match storage.delete_inactive_sessions(None, cutoff).await {
                    Ok(0) => {}
                    Ok(deleted) => tracing::info!(deleted, "deleted inactive sessions"),
                    Err(err) => tracing::warn!(error = %err, "session retention failed"),
                }
            }
        })
    }

    pub async fn active_runs_count(&self) -> usize {
        self.runs.read().await.len()
    }

    /// Evicts completed run handles past `run_ttl` and enforces `max_retained_runs` cap.
    pub async fn evict_expired_runs(&self) -> usize {
        let now = Instant::now();
        let snapshot: Vec<(String, Instant, Option<Instant>)> = {
            let guard = self.runs.read().await;
            let mut entries = Vec::with_capacity(guard.len());
            for (id, handle) in guard.iter() {
                let done_at = *handle.completed_at.read().await;
                entries.push((id.clone(), handle.created_at, done_at));
            }
            entries
        };

        let mut to_remove: Vec<String> = snapshot
            .iter()
            .filter_map(|(id, _, done_at)| {
                done_at.and_then(|ts| {
                    if now.saturating_duration_since(ts) >= self.run_ttl {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
            })
            .collect();

        let remaining = snapshot.len().saturating_sub(to_remove.len());
        if remaining > self.max_retained_runs {
            let excess = remaining - self.max_retained_runs;
            let mut completed: Vec<(String, Instant)> = snapshot
                .into_iter()
                .filter(|(id, _, done_at)| done_at.is_some() && !to_remove.contains(id))
                .map(|(id, created_at, done_at)| (id, done_at.unwrap_or(created_at)))
                .collect();
            completed.sort_by_key(|(_, ts)| *ts);
            for (id, _) in completed.into_iter().take(excess) {
                to_remove.push(id);
            }
        }

        if to_remove.is_empty() {
            return 0;
        }
        let mut guard = self.runs.write().await;
        let mut removed = 0usize;
        for id in to_remove {
            if guard.remove(&id).is_some() {
                removed += 1;
            }
        }
        removed
    }

    pub fn with_audit_exporter(mut self, exporter: Arc<dyn AuditExporter>) -> Self {
        self.audit_exporter = exporter;
        self
    }

    pub fn with_auth(mut self, auth: ServerAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Mounts a custom pluggable [`ServerAuthorizer`] for application-specific RBAC/ABAC.
    pub fn with_authorizer(mut self, authorizer: Arc<dyn ServerAuthorizer>) -> Self {
        self.authorizer = authorizer;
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

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CancelRunResponse {
    pub run_id: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct ListMessagesQuery {
    #[serde(default = "default_messages_limit")]
    pub limit: usize,
}

fn default_messages_limit() -> usize {
    50
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionMessagesResponse {
    pub session_id: String,
    pub count: usize,
    pub messages: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct IngestDocumentRequest {
    pub doc_id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct IngestDocumentResponse {
    pub doc_id: String,
    pub chunks_indexed: usize,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeTocResponse {
    pub doc_id: String,
    pub doc_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_code: Option<String>,
    pub compact_toc: String,
    pub outline: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeSearchRequest {
    pub query: String,
    #[serde(default = "default_search_top_k")]
    pub top_k: usize,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
}

fn default_search_top_k() -> usize {
    5
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeSearchResponse {
    pub count: usize,
    pub hits: Vec<serde_json::Value>,
    pub citations: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_context: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_classification: Option<u8>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeGraphQueryRequest {
    /// "impact" | "local_k_hop" | "shortest_path" | "global_community"
    pub mode: String,
    pub query: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default = "default_graph_hops")]
    pub max_hops: usize,
    #[serde(default = "default_graph_limit")]
    pub limit: usize,
}

fn default_graph_hops() -> usize {
    2
}

fn default_graph_limit() -> usize {
    25
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeGraphQueryResponse {
    pub mode: String,
    pub summary_text: String,
    pub seed_nodes: Vec<serde_json::Value>,
    pub nodes: Vec<serde_json::Value>,
    pub edges: Vec<serde_json::Value>,
    pub evidence_chunk_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortest_path: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct AgUiQueryParams {
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// Default dynamic `AgUiTargetResolver` backed by `AgentRegistry` when the caller
/// has not supplied a custom `AppState::with_agui_adapter(...)`.
struct RegistryAgUiResolver {
    registry: AgentRegistry,
    explicit_target: Option<String>,
    header_target: Option<String>,
    query_target: Option<String>,
    default_agent_id: Option<String>,
}

#[async_trait::async_trait]
impl AgUiTargetResolver for RegistryAgUiResolver {
    async fn resolve(
        &self,
        _ctx: &RunContext,
        input: &RunAgentInput,
    ) -> Result<Arc<dyn Member>, RagoError> {
        let forwarded_target = input
            .forwarded_props
            .get("agentId")
            .or_else(|| input.forwarded_props.get("agent"))
            .and_then(|v| v.as_str())
            .map(String::from);

        let chosen_id = self
            .explicit_target
            .clone()
            .or(forwarded_target)
            .or_else(|| self.header_target.clone())
            .or_else(|| self.query_target.clone())
            .or_else(|| self.default_agent_id.clone())
            .or_else(|| {
                let specs = self.registry.list_specs();
                if specs.len() == 1 {
                    Some(specs[0].id.clone())
                } else {
                    None
                }
            });

        let Some(agent_id) = chosen_id else {
            return Err(RagoError::InvalidSpec(
                "no target agent specified for AG-UI request (set forwardedProps.agentId, X-Rago-Agent-Id, or default_agent_id)".to_string(),
            ));
        };

        let reg = self.registry.get(&agent_id).ok_or_else(|| {
            RagoError::InvalidSpec(format!("AG-UI target agent '{agent_id}' not found"))
        })?;
        Ok(reg.agent as Arc<dyn Member>)
    }
}

/// Constructs the complete `rago-server` Axum `Router` with REST, SSE, OpenAPI,
/// AG-UI 1.0 (CopilotKit compatible), Session History, Knowledge/Graph APIs, Run Cancellation,
/// Right-to-Erasure, and Polyglot External Gateway Webhook Bridge endpoints.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/openapi.json", get(openapi_json))
        .route("/v1/agents", get(list_agents).post(upsert_agent))
        .route("/v1/agents/{id}", delete(delete_agent))
        .route("/v1/ag-ui", post(agui_run_dynamic))
        .route("/v1/ag-ui/{target_id}", post(agui_run_targeted))
        .route("/v1/runs", get(list_runs_api).post(create_run))
        .route("/v1/runs/{id}", get(get_run_api))
        .route("/v1/runs/{id}/messages", get(list_run_messages))
        .route("/v1/runs/{id}/stream", get(stream_run))
        .route("/v1/runs/{id}/approve", post(approve_run))
        .route("/v1/runs/{id}/cancel", post(cancel_run))
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/sessions/{id}", delete(delete_session))
        .route("/v1/sessions/{id}/messages", get(list_session_messages))
        .route("/v1/knowledge/ingest", post(ingest_knowledge))
        .route("/v1/knowledge/docs/{id}/toc", get(get_knowledge_toc))
        .route("/v1/knowledge/search", post(search_knowledge_api))
        .route("/v1/knowledge/graph/query", post(query_knowledge_graph_api))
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
    let principal = authenticate_or_401(&state.auth, &headers)?;
    require_agent_manager(&state, &principal)?;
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

/// Unregisters an agent (#135). Runs in progress finish normally.
#[utoipa::path(
    delete,
    path = "/v1/agents/{id}",
    params(("id" = String, Path, description = "Agent identifier")),
    responses(
        (status = 204, description = "Agent removed"),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Agent not found", body = ErrorBody)
    )
)]
pub(crate) async fn delete_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    require_agent_manager(&state, &principal)?;
    if !state.registry.remove(&agent_id) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{agent_id}' not found"),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// S28: Restrict shared Agent registry mutations through `ServerAuthorizer` (admin-only by default
/// when auth is enabled).
fn require_agent_manager(state: &AppState, principal: &Principal) -> Result<(), ApiError> {
    if state.auth.require_auth && !state.authorizer.can_manage_agents(principal) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AGENT_MANAGE_FORBIDDEN",
            "insufficient privileges to register or modify agents",
        ));
    }
    Ok(())
}

/// Dynamic AG-UI 1.0 SSE endpoint (CopilotKit-compatible) resolving any `Agent`, `Team`,
/// or custom `AgUiTargetResolver` without requiring a fixed `agent_id` in the URL.
#[utoipa::path(
    post,
    path = "/v1/ag-ui",
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "AG-UI 1.0 Server-Sent Events stream (RUN_STARTED, THINKING_*, TEXT_MESSAGE_*, TOOL_CALL_*, STATE_*, CUSTOM, RUN_FINISHED)"),
        (status = 400, description = "Invalid AG-UI input or unresolved target agent", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody)
    )
)]
pub(crate) async fn agui_run_dynamic(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AgUiQueryParams>,
    Json(input): Json<RunAgentInput>,
) -> Result<Response, ApiError> {
    dispatch_agui_sse(state, headers, None, query.agent_id, input).await
}

/// Optional explicit-target AG-UI 1.0 SSE alias (`POST /v1/ag-ui/{target_id}`).
#[utoipa::path(
    post,
    path = "/v1/ag-ui/{target_id}",
    params(("target_id" = String, Path, description = "Optional explicit target agent or team ID")),
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "AG-UI 1.0 Server-Sent Events stream"),
        (status = 400, description = "Invalid AG-UI input or target not found", body = ErrorBody),
        (status = 401, description = "Unauthorized", body = ErrorBody)
    )
)]
pub(crate) async fn agui_run_targeted(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(target_id): Path<String>,
    Query(query): Query<AgUiQueryParams>,
    Json(input): Json<RunAgentInput>,
) -> Result<Response, ApiError> {
    dispatch_agui_sse(state, headers, Some(target_id), query.agent_id, input).await
}

async fn dispatch_agui_sse(
    state: AppState,
    headers: HeaderMap,
    path_target: Option<String>,
    query_target: Option<String>,
    input: RunAgentInput,
) -> Result<Response, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    if !input.thread_id.trim().is_empty() {
        verify_session_access(state.storage.as_ref(), &input.thread_id, &principal).await?;
    }
    let header_target = headers
        .get("x-rago-agent-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let run_cancel = CancellationToken::new();
    let mut ctx = RunContext::new()
        .with_tenant_id(&principal.tenant_id)
        .with_cancel(run_cancel.clone());
    if !input.thread_id.trim().is_empty() {
        ctx.session_id = input.thread_id.clone();
    }
    if !input.run_id.trim().is_empty() {
        ctx.run_id = input.run_id.clone();
    }
    let agui_run_id = ctx.run_id.clone();
    ctx.principal = Some(principal.clone());
    if let Some(ref tid) = path_target {
        ctx.metadata
            .insert("rago.agui.path_target".to_string(), json!(tid));
    }
    if let Some(ref hid) = header_target {
        ctx.metadata
            .insert("rago.agui.header_target".to_string(), json!(hid));
    }

    // #94: Track AG-UI runs in `state.runs` so `POST /v1/runs/{id}/approve` and `/cancel`
    // work seamlessly alongside native `RunAgentInput.resume`.
    let resolved_agent_hint = path_target
        .clone()
        .or_else(|| {
            input
                .forwarded_props
                .get("agentId")
                .or_else(|| input.forwarded_props.get("agent"))
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .or_else(|| header_target.clone())
        .or_else(|| query_target.clone())
        .or_else(|| state.default_agent_id.clone())
        .unwrap_or_default();
    let _ = state.evict_expired_runs().await;
    // S35: the client picks `runId`, so it must not be able to name somebody else's run.
    let run_id_taken = || {
        ApiError::new(
            StatusCode::CONFLICT,
            "RUN_ID_CONFLICT",
            "runId is already in use; generate a new one",
        )
    };
    if let Some(run) = state.storage.get_run(&agui_run_id).await?
        && (run.tenant_id != principal.tenant_id
            || run
                .subject_id
                .as_ref()
                .is_some_and(|owner| *owner != principal.subject_id))
    {
        return Err(run_id_taken());
    }
    let (agui_tx, _) = broadcast::channel::<RunEvent>(64);
    let completed_at = Arc::new(RwLock::new(None));
    {
        let mut runs = state.runs.write().await;
        if let Some(existing) = runs.get(&agui_run_id)
            && (existing.tenant_id != principal.tenant_id
                || existing.subject_id.as_ref() != Some(&principal.subject_id))
        {
            return Err(run_id_taken());
        }
        runs.insert(
            agui_run_id,
            ActiveRunHandle {
                agent_id: resolved_agent_hint,
                session_id: ctx.session_id.clone(),
                tenant_id: principal.tenant_id,
                subject_id: Some(principal.subject_id),
                cancel: run_cancel,
                created_at: Instant::now(),
                completed_at: Arc::clone(&completed_at),
                history: Arc::new(RwLock::new(Vec::new())),
                tx: agui_tx,
            },
        );
    }
    let mut tracker = AgUiRunTracker {
        state: state.clone(),
        completed_at,
        paused: false,
    };

    let adapter = if let Some(custom) = &state.agui_adapter {
        Arc::clone(custom)
    } else {
        Arc::new(AgUiAdapter::with_resolver(Arc::new(RegistryAgUiResolver {
            registry: state.registry.clone(),
            explicit_target: path_target,
            header_target,
            query_target,
            default_agent_id: state.default_agent_id.clone(),
        })))
    };

    let agui_stream = adapter.run_stream(ctx, input).await?;
    let sse_stream = agui_stream
        .filter_map(move |evt| {
            tracker.observe(&evt);
            let event = serde_json::to_string(&evt)
                .ok()
                .map(|payload| Ok::<Event, Infallible>(Event::default().data(payload)));
            async move { event }
        })
        .boxed();

    Ok(Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// Marks an AG-UI run as finished once its event stream ends, fails or is dropped by the client,
/// so `evict_expired_runs` can release it (#119). Runs waiting for approval stay (#95).
struct AgUiRunTracker {
    state: AppState,
    completed_at: Arc<RwLock<Option<Instant>>>,
    paused: bool,
}

impl AgUiRunTracker {
    fn observe(&mut self, evt: &AgUiEvent) {
        if let AgUiEvent::RunFinished { outcome, .. } = evt {
            self.paused = matches!(outcome, Some(AgUiRunOutcome::Interrupt { .. }));
        }
    }
}

impl Drop for AgUiRunTracker {
    fn drop(&mut self) {
        if self.paused {
            return;
        }
        let now = Instant::now();
        // Uncontended in practice; the task below covers the rare case of a concurrent reader.
        let marked = match self.completed_at.try_write() {
            Ok(mut slot) => {
                *slot = Some(now);
                true
            }
            Err(_) => false,
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let state = self.state.clone();
            let completed_at = Arc::clone(&self.completed_at);
            runtime.spawn(async move {
                if !marked {
                    *completed_at.write().await = Some(now);
                }
                let _ = state.evict_expired_runs().await;
            });
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListSessionsQuery {
    /// Admins only; everyone else always sees their own sessions.
    #[serde(default)]
    pub subject_id: Option<String>,
    #[serde(default = "default_runs_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListRunsQuery {
    #[serde(default)]
    pub session_id: Option<String>,
    /// Admins only; everyone else always sees their own runs.
    #[serde(default)]
    pub subject_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    /// RFC 3339, inclusive.
    #[serde(default)]
    pub created_from: Option<chrono::DateTime<chrono::Utc>>,
    /// RFC 3339, exclusive.
    #[serde(default)]
    pub created_to: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default = "default_runs_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_runs_limit() -> usize {
    50
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RunHistoryResponse {
    pub count: usize,
    pub runs: Vec<serde_json::Value>,
}

#[utoipa::path(
    get,
    path = "/v1/runs",
    params(
        ("session_id" = Option<String>, Query, description = "Only runs of this session"),
        ("subject_id" = Option<String>, Query, description = "Only runs of this subject (admin only)"),
        ("agent_id" = Option<String>, Query, description = "Only runs of this agent"),
        ("status" = Option<String>, Query, description = "running, completed, paused, awaiting_client, failed or cancelled"),
        ("created_from" = Option<String>, Query, description = "RFC 3339 time, inclusive"),
        ("created_to" = Option<String>, Query, description = "RFC 3339 time, exclusive"),
        ("limit" = Option<usize>, Query, description = "1 to 500, default 50"),
        ("offset" = Option<usize>, Query, description = "Number of runs to skip")
    ),
    responses((status = 200, description = "Tenant-scoped persisted run history", body = RunHistoryResponse))
)]
pub(crate) async fn list_runs_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListRunsQuery>,
) -> Result<Json<RunHistoryResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    if let Some(ref sid) = query.session_id {
        verify_session_access(state.storage.as_ref(), sid, &principal).await?;
    }
    let is_admin = principal.roles.iter().any(|r| r == "admin");
    let filter = RunQuery {
        session_id: query.session_id,
        subject_id: if is_admin {
            query.subject_id
        } else {
            Some(principal.subject_id.clone())
        },
        include_unowned: !is_admin,
        agent_id: query.agent_id,
        status: query.status,
        created_from: query.created_from,
        created_to: query.created_to,
        limit: query.limit.clamp(1, 500),
        offset: query.offset,
    };
    let runs = state
        .storage
        .query_runs(&principal.tenant_id, &filter)
        .await?;
    let visible: Vec<serde_json::Value> = runs
        .into_iter()
        .filter_map(|r| serde_json::to_value(r).ok())
        .collect();
    Ok(Json(RunHistoryResponse {
        count: visible.len(),
        runs: visible,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/runs/{id}",
    params(("id" = String, Path, description = "Run identifier")),
    responses(
        (status = 200, description = "Persisted run record detail", body = serde_json::Value),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Run not found", body = ErrorBody)
    )
)]
pub(crate) async fn get_run_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let record = load_visible_run(&state, &principal, &run_id).await?;
    let val = serde_json::to_value(record).map_err(RagoError::from)?;
    Ok(Json(val))
}

/// Loads a stored run if the caller may see it.
async fn load_visible_run(
    state: &AppState,
    principal: &Principal,
    run_id: &str,
) -> Result<RunRecord, ApiError> {
    let record = state.storage.get_run(run_id).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            format!("run '{run_id}' not found"),
        )
    })?;
    if record.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot access run belonging to another tenant",
        ));
    }
    if let Some(ref owner_sub) = record.subject_id {
        let is_admin = principal.roles.iter().any(|r| r == "admin");
        if owner_sub != &principal.subject_id && !is_admin {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "RUN_FORBIDDEN",
                "cannot access run belonging to another subject",
            ));
        }
    }
    Ok(record)
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RunMessagesResponse {
    pub run_id: String,
    pub count: usize,
    pub messages: Vec<serde_json::Value>,
}

/// Messages one run added to its session: the question, tool calls with their results, and the
/// answer (#132). Personal data is masked, as it is in storage.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/messages",
    params(("id" = String, Path, description = "Run identifier")),
    responses(
        (status = 200, description = "Messages recorded by this run", body = RunMessagesResponse),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Run not found", body = ErrorBody)
    )
)]
pub(crate) async fn list_run_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<RunMessagesResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let record = load_visible_run(&state, &principal, &run_id).await?;
    let messages = displayable_messages(
        state
            .storage
            .list_run_messages(&record.tenant_id, &run_id)
            .await?,
    );
    Ok(Json(RunMessagesResponse {
        run_id,
        count: messages.len(),
        messages,
    }))
}

/// Reasoning blocks are kept for replay to the model, not for display.
fn displayable_messages(messages: Vec<Message>) -> Vec<serde_json::Value> {
    messages
        .into_iter()
        .map(Message::without_reasoning)
        .filter(|m| !m.content.is_empty())
        .filter_map(|m| serde_json::to_value(m).ok())
        .collect()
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

    let _ = state.evict_expired_runs().await;

    let session_id = match req.session_id {
        Some(sid) => {
            verify_session_access(state.storage.as_ref(), &sid, &principal).await?;
            sid
        }
        None => format!("sess_{}", Uuid::new_v4()),
    };
    let run_cancel = CancellationToken::new();
    let mut ctx = RunContext::new()
        .with_session_id(&session_id)
        .with_tenant_id(&principal.tenant_id)
        .with_cancel(run_cancel.clone());
    ctx.principal = Some(principal.clone());
    let run_id = ctx.run_id.clone();

    // #96: Generous broadcast buffer (1024) + cursor-based catch-up from `history` on Lagged.
    let (tx, _) = broadcast::channel::<RunEvent>(1024);
    let history = Arc::new(RwLock::new(Vec::new()));
    let completed_at = Arc::new(RwLock::new(None));
    let handle = ActiveRunHandle {
        agent_id: req.agent_id.clone(),
        session_id: session_id.clone(),
        tenant_id: principal.tenant_id.clone(),
        subject_id: Some(principal.subject_id.clone()),
        cancel: run_cancel,
        created_at: Instant::now(),
        completed_at: Arc::clone(&completed_at),
        history: Arc::clone(&history),
        tx: tx.clone(),
    };
    state.runs.write().await.insert(run_id.clone(), handle);

    let agent = Arc::clone(&registered.agent);
    let input = RunInput::new(req.message);

    if req.stream {
        let stream = agent.run_stream(ctx, input).await?;
        let state_bg = state.clone();
        tokio::spawn(async move {
            pump_run_stream(stream, history, tx, completed_at).await;
            let _ = state_bg.evict_expired_runs().await;
        });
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
            *completed_at.write().await = Some(Instant::now());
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
        Err(err) => {
            *completed_at.write().await = Some(Instant::now());
            Err(ApiError::from(err))
        }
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

    if handle.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot access run belonging to another tenant",
        ));
    }
    if !state
        .authorizer
        .can_access_run(&principal, handle.subject_id.as_deref())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SUBJECT_MISMATCH",
            "cannot stream run belonging to another subject",
        ));
    }

    // #96: Subscribe BEFORE snapshotting history so ZERO events are ever lost between snapshot
    // and live delivery, and track a cursor into `handle.history` so `RecvError::Lagged(_)`
    // seamlessly catches up instead of terminating the SSE stream prematurely!
    let mut rx = handle.tx.subscribe();
    let snapshot = handle.history.read().await.clone();
    let already_terminal = snapshot.iter().any(is_terminal_event);
    let history = Arc::clone(&handle.history);

    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(256);
    tokio::spawn(async move {
        let mut cursor = snapshot.len();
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
        loop {
            match rx.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    let pending: Vec<RunEvent> = {
                        let hist = history.read().await;
                        if cursor < hist.len() {
                            hist[cursor..].to_vec()
                        } else {
                            Vec::new()
                        }
                    };
                    cursor += pending.len();
                    for evt in pending {
                        let terminal = is_terminal_event(&evt);
                        if let Ok(json_str) = serde_json::to_string(&evt) {
                            let sse_evt = Event::default().event("rago_event").data(json_str);
                            if out_tx.send(Ok(sse_evt)).await.is_err() {
                                return;
                            }
                        }
                        if terminal {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let pending: Vec<RunEvent> = {
                        let hist = history.read().await;
                        if cursor < hist.len() {
                            hist[cursor..].to_vec()
                        } else {
                            Vec::new()
                        }
                    };
                    for evt in pending {
                        if let Ok(json_str) = serde_json::to_string(&evt) {
                            let sse_evt = Event::default().event("rago_event").data(json_str);
                            if out_tx.send(Ok(sse_evt)).await.is_err() {
                                return;
                            }
                        }
                    }
                    break;
                }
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
    let handle_opt = state.runs.read().await.get(&run_id).cloned();

    // #95: Fall back to durable `Storage` checkpoint/run metadata when the run is not in RAM
    // (survives server restarts, TTL eviction, and multi-node deployments!).
    let (agent_id, run_tenant_id, run_subject_id, session_id) = if let Some(ref handle) = handle_opt
    {
        let resolved_agent_id = if !handle.agent_id.is_empty() {
            handle.agent_id.clone()
        } else if let Some(cp) = state.storage.load_checkpoint(&req.checkpoint_id).await? {
            cp.agent_id
        } else {
            String::new()
        };
        (
            resolved_agent_id,
            handle.tenant_id.clone(),
            handle.subject_id.clone(),
            String::new(),
        )
    } else if let Some(cp) = state.storage.load_checkpoint(&req.checkpoint_id).await? {
        if cp.run_id != run_id {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "CHECKPOINT_RUN_MISMATCH",
                format!(
                    "checkpoint '{}' does not belong to run '{run_id}'",
                    req.checkpoint_id
                ),
            ));
        }
        let agent_id = if !cp.agent_id.is_empty() {
            cp.agent_id
        } else if let Some(rec) = state.storage.get_run(&run_id).await? {
            rec.agent_id
        } else {
            String::new()
        };
        (agent_id, cp.tenant_id, cp.subject_id, cp.session_id)
    } else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            format!("run '{run_id}' not found"),
        ));
    };

    if run_tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot approve run belonging to another tenant",
        ));
    }
    if !state
        .authorizer
        .can_access_run(&principal, run_subject_id.as_deref())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SUBJECT_MISMATCH",
            "cannot approve run belonging to another subject",
        ));
    }

    let registered = state.registry.get(&agent_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "AGENT_NOT_FOUND",
            format!("agent '{agent_id}' not found"),
        )
    })?;

    let mut ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal);
    ctx.metadata
        .insert("rago.expected_run_id".to_string(), json!(run_id));

    match registered
        .agent
        .resume_with_feedback(ctx, &req.checkpoint_id, req.decision.into(), req.feedback)
        .await
    {
        Ok(output) => {
            if let Some(ref handle) = handle_opt {
                *handle.completed_at.write().await = Some(Instant::now());
            }
            Ok(Json(CreateRunResponse {
                run_id: output.run_id,
                session_id,
                status: "completed".to_string(),
                text: Some(output.text),
                checkpoint_id: None,
                stream_url: None,
            }))
        }
        Err(RagoError::ApprovalRequired { checkpoint_id }) => Ok(Json(CreateRunResponse {
            run_id,
            session_id,
            status: "paused_approval_required".to_string(),
            text: None,
            checkpoint_id: Some(checkpoint_id),
            stream_url: None,
        })),
        Err(RagoError::Storage(msg))
            if msg.contains("already consumed") || msg.contains("not found") =>
        {
            Err(ApiError::new(
                StatusCode::CONFLICT,
                "CHECKPOINT_UNAVAILABLE",
                msg,
            ))
        }
        Err(err) => {
            if let Some(ref handle) = handle_opt {
                *handle.completed_at.write().await = Some(Instant::now());
            }
            Err(ApiError::from(err))
        }
    }
}

#[utoipa::path(
    post,
    path = "/v1/runs/{id}/cancel",
    params(("id" = String, Path, description = "Run identifier to cancel")),
    responses(
        (status = 200, description = "Cancellation triggered for run", body = CancelRunResponse),
        (status = 404, description = "Run not found", body = ErrorBody)
    )
)]
pub(crate) async fn cancel_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<CancelRunResponse>, ApiError> {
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
    if handle.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "TENANT_MISMATCH",
            "cannot cancel run belonging to another tenant",
        ));
    }
    if !state
        .authorizer
        .can_cancel_run(&principal, handle.subject_id.as_deref())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SUBJECT_MISMATCH",
            "cannot cancel run belonging to another subject",
        ));
    }

    handle.cancel.cancel();
    *handle.completed_at.write().await = Some(Instant::now());
    let fail = RunEvent::RunFailed {
        error_code: "CANCELLED".to_string(),
        safe_message: "run cancelled by operator".to_string(),
    };
    handle.history.write().await.push(fail.clone());
    let _ = handle.tx.send(fail);

    Ok(Json(CancelRunResponse {
        run_id,
        status: "cancelled".to_string(),
    }))
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/messages",
    params(("id" = String, Path, description = "Session identifier")),
    responses((status = 200, description = "Persisted conversation history for session", body = SessionMessagesResponse))
)]
pub(crate) async fn list_session_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(query): Query<ListMessagesQuery>,
) -> Result<Json<SessionMessagesResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    verify_session_access(state.storage.as_ref(), &session_id, &principal).await?;
    let limit = query.limit.clamp(1, 500);
    let msgs: Vec<Message> = state.storage.list_messages(&session_id, limit).await?;
    let serialized = displayable_messages(msgs);
    Ok(Json(SessionMessagesResponse {
        session_id,
        count: serialized.len(),
        messages: serialized,
    }))
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionListResponse {
    pub count: usize,
    pub sessions: Vec<serde_json::Value>,
}

/// Lists stored conversations, most recently active first (#147).
#[utoipa::path(
    get,
    path = "/v1/sessions",
    params(
        ("subject_id" = Option<String>, Query, description = "Only sessions of this subject (admin only)"),
        ("limit" = Option<usize>, Query, description = "1 to 500, default 50"),
        ("offset" = Option<usize>, Query, description = "Number of sessions to skip")
    ),
    responses((status = 200, description = "Stored sessions", body = SessionListResponse))
)]
pub(crate) async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListSessionsQuery>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let subject_id = if principal.roles.iter().any(|r| r == "admin") {
        query.subject_id
    } else {
        Some(principal.subject_id.clone())
    };
    let sessions: Vec<serde_json::Value> = state
        .storage
        .list_sessions(
            &principal.tenant_id,
            subject_id.as_deref(),
            query.limit.clamp(1, 500),
            query.offset,
        )
        .await?
        .into_iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .collect();
    Ok(Json(SessionListResponse {
        count: sessions.len(),
        sessions,
    }))
}

/// Deletes one conversation with its messages, runs and checkpoints (#147). Long-term memories
/// belong to the subject; remove them with `DELETE /v1/subjects/{id}`.
#[utoipa::path(
    delete,
    path = "/v1/sessions/{id}",
    params(("id" = String, Path, description = "Session identifier")),
    responses(
        (status = 204, description = "Session deleted"),
        (status = 403, description = "Forbidden", body = ErrorBody),
        (status = 404, description = "Session not found", body = ErrorBody),
        (status = 409, description = "A run of this session is still executing", body = ErrorBody)
    )
)]
pub(crate) async fn delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    verify_session_access(state.storage.as_ref(), &session_id, &principal).await?;
    // A run that is still going would write its answer into the session after the deletion.
    if state
        .session_is_busy(&principal.tenant_id, &session_id)
        .await?
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SESSION_BUSY",
            "a run of this session is still executing; cancel it or wait for it to finish",
        ));
    }
    let owner = state.storage.get_session_owner(&session_id).await?;
    if owner.is_none()
        || !state
            .storage
            .delete_session(&principal.tenant_id, &session_id)
            .await?
    {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "SESSION_NOT_FOUND",
            format!("session '{session_id}' not found"),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Enforces tenant and subject ownership on any operation touching an existing `session_id`.
async fn verify_session_access(
    storage: &dyn Storage,
    session_id: &str,
    principal: &Principal,
) -> Result<(), ApiError> {
    let Some(owner) = storage.get_session_owner(session_id).await? else {
        return Ok(());
    };
    if owner.tenant_id != principal.tenant_id {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "SESSION_FORBIDDEN",
            "cannot access session belonging to another tenant",
        ));
    }
    if let Some(ref owner_subject) = owner.subject_id {
        let is_admin = principal.roles.iter().any(|r| r == "admin");
        if owner_subject != &principal.subject_id && !is_admin {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "SESSION_FORBIDDEN",
                "cannot access session belonging to another subject",
            ));
        }
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/v1/knowledge/ingest",
    request_body = IngestDocumentRequest,
    responses(
        (status = 200, description = "Document chunked, embedded, and indexed into KnowledgeBase", body = IngestDocumentResponse),
        (status = 503, description = "KnowledgeBase is not configured on this server", body = ErrorBody)
    )
)]
pub(crate) async fn ingest_knowledge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<IngestDocumentRequest>,
) -> Result<Json<IngestDocumentResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    if state.knowledge_base.is_none() && state.knowledge_engine.is_none() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "KNOWLEDGE_NOT_CONFIGURED",
            "knowledge base is not configured on this server instance",
        ));
    }
    if req.doc_id.trim().is_empty() || req.content.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_DOCUMENT",
            "doc_id and content must not be empty",
        ));
    }

    // S19: Always bind `tenant_id` strictly to the authenticated principal (ignoring any
    // client-supplied `tenant_id`) and injectively scope `doc_id` by tenant so another tenant
    // ingesting the same `doc_id` can NEVER overwrite or poison this tenant's document.
    let scoped_doc_id = scope_doc_id_for_tenant(&principal.tenant_id, &req.doc_id);
    let mut doc = Document::new(&scoped_doc_id, &req.title, &req.content);
    for (k, v) in req.metadata {
        doc.metadata.insert(k, v);
    }
    doc.metadata
        .insert("tenant_id".to_string(), json!(principal.tenant_id));
    doc.metadata
        .insert("rago.client_doc_id".to_string(), json!(req.doc_id));

    // #74: If a non-"default" tenant re-ingests a document that was originally stored under a
    // legacy unscoped `req.doc_id` owned by this SAME tenant, delete the legacy unscoped copy
    // first so search/TOC never return duplicate hits (never touching another tenant's doc!).
    if scoped_doc_id != req.doc_id {
        let mut tenant_ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
        tenant_ctx.principal = Some(principal.clone());
        if let Some(engine) = &state.knowledge_engine
            && engine
                .get_authorized_outline(&tenant_ctx, &req.doc_id)
                .await
                .ok()
                .flatten()
                .is_some()
        {
            let _ = engine.delete_document(&req.doc_id).await;
        }
        if let Some(vs) = &state.vector_store {
            vs.delete_by_doc_for_tenant(&principal.tenant_id, &req.doc_id)
                .await?;
        }
    }

    let mut chunks_indexed = 0usize;
    if let Some(engine) = &state.knowledge_engine {
        let report = engine.ingest_document(&doc).await?;
        chunks_indexed = report.total_chunks;
    }
    if let Some(kb) = &state.knowledge_base {
        let kb_chunks = kb.ingest_document(&doc).await?;
        if chunks_indexed == 0 {
            chunks_indexed = kb_chunks;
        }
    }
    Ok(Json(IngestDocumentResponse {
        doc_id: req.doc_id,
        chunks_indexed,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/knowledge/docs/{id}/toc",
    params(("id" = String, Path, description = "Document ID or canonical document code")),
    responses(
        (status = 200, description = "Hierarchical document Table of Contents", body = KnowledgeTocResponse),
        (status = 404, description = "Document not found or not authorized", body = ErrorBody),
        (status = 503, description = "KnowledgeEngine is not configured", body = ErrorBody)
    )
)]
pub(crate) async fn get_knowledge_toc(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
) -> Result<Json<KnowledgeTocResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let Some(engine) = &state.knowledge_engine else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "KNOWLEDGE_ENGINE_NOT_CONFIGURED",
            "knowledge engine is not configured on this server instance",
        ));
    };

    let scoped_lookup = scope_doc_id_for_tenant(&principal.tenant_id, &doc_id);
    let mut ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal.clone());

    let outline = match engine.get_authorized_outline(&ctx, &scoped_lookup).await? {
        Some(o) => o,
        None => match engine.get_authorized_outline(&ctx, &doc_id).await? {
            Some(o) => o,
            None => {
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    "DOCUMENT_NOT_FOUND",
                    format!("document '{doc_id}' not found or not authorized"),
                ));
            }
        },
    };

    let compact_toc = outline.render_compact_toc();
    let outline_val = serde_json::to_value(&outline).map_err(RagoError::from)?;
    let visible_doc_id = unscope_doc_id_for_tenant(&principal.tenant_id, &outline.doc_id);
    Ok(Json(KnowledgeTocResponse {
        doc_id: visible_doc_id,
        doc_title: outline.doc_title,
        canonical_code: outline.canonical_code,
        compact_toc,
        outline: outline_val,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/knowledge/search",
    request_body = KnowledgeSearchRequest,
    responses(
        (status = 200, description = "Pre-filtered Hybrid + Graph RAG search results", body = KnowledgeSearchResponse),
        (status = 503, description = "KnowledgeEngine is not configured", body = ErrorBody)
    )
)]
pub(crate) async fn search_knowledge_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<KnowledgeSearchRequest>,
) -> Result<Json<KnowledgeSearchResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let Some(engine) = &state.knowledge_engine else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "KNOWLEDGE_ENGINE_NOT_CONFIGURED",
            "knowledge engine is not configured on this server instance",
        ));
    };
    if req.query.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY",
            "query must not be empty",
        ));
    }

    let mode_override = match req.mode.as_deref() {
        None => None,
        Some("lexical_only") => Some(RetrievalMode::LexicalOnly),
        Some("vector_only") => Some(RetrievalMode::VectorOnly),
        Some("hybrid") => Some(RetrievalMode::Hybrid),
        Some("hybrid_graph") => Some(RetrievalMode::HybridGraph),
        Some(other) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "INVALID_MODE",
                format!("unsupported retrieval mode '{other}'"),
            ));
        }
    };

    let tenant_for_unscope = principal.tenant_id.clone();
    let mut ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal);

    let res = engine
        .search_hybrid(
            &ctx,
            &KnowledgeQuery {
                text: req.query,
                top_k: req.top_k.clamp(1, 50),
                namespace: req.namespace,
            },
            mode_override,
        )
        .await?;

    let hits: Vec<serde_json::Value> = res
        .hits
        .iter()
        .filter_map(|h| {
            let mut val = serde_json::to_value(h).ok()?;
            if let Some(obj) = val.as_object_mut()
                && let Some(raw_id) = obj.get("doc_id").and_then(|v| v.as_str())
            {
                let clean = unscope_doc_id_for_tenant(&tenant_for_unscope, raw_id);
                obj.insert("doc_id".to_string(), json!(clean));
            }
            Some(val)
        })
        .collect();
    let graph_context = res
        .graph_context
        .as_ref()
        .and_then(|g| serde_json::to_value(g).ok());

    Ok(Json(KnowledgeSearchResponse {
        count: hits.len(),
        hits,
        citations: res.citations,
        graph_context,
        max_classification: res.max_classification.map(u8::from),
    }))
}

#[utoipa::path(
    post,
    path = "/v1/knowledge/graph/query",
    request_body = KnowledgeGraphQueryRequest,
    responses(
        (status = 200, description = "ACL-aware Knowledge Graph query result", body = KnowledgeGraphQueryResponse),
        (status = 503, description = "KnowledgeEngine is not configured", body = ErrorBody)
    )
)]
pub(crate) async fn query_knowledge_graph_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<KnowledgeGraphQueryRequest>,
) -> Result<Json<KnowledgeGraphQueryResponse>, ApiError> {
    let principal = authenticate_or_401(&state.auth, &headers)?;
    let Some(engine) = &state.knowledge_engine else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "KNOWLEDGE_ENGINE_NOT_CONFIGURED",
            "knowledge engine is not configured on this server instance",
        ));
    };

    let mode = match req.mode.as_str() {
        "impact" => GraphQueryMode::Impact,
        "local_k_hop" | "local_khop" => GraphQueryMode::LocalKHop,
        "shortest_path" => GraphQueryMode::ShortestPath,
        "global_community" | "global" => GraphQueryMode::GlobalCommunity,
        other => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "INVALID_GRAPH_MODE",
                format!("unsupported graph query mode '{other}'"),
            ));
        }
    };

    let mut ctx = RunContext::new().with_tenant_id(&principal.tenant_id);
    ctx.principal = Some(principal);

    let res = engine
        .query_graph(
            &ctx,
            &GraphQueryRequest {
                mode,
                query: req.query,
                target: req.target,
                max_hops: req.max_hops.clamp(1, 4),
                limit: req.limit.clamp(1, 100),
            },
        )
        .await?;

    Ok(Json(KnowledgeGraphQueryResponse {
        mode: res.mode,
        summary_text: res.summary_text,
        seed_nodes: res
            .seed_nodes
            .iter()
            .filter_map(|n| serde_json::to_value(n).ok())
            .collect(),
        nodes: res
            .subgraph
            .nodes
            .iter()
            .filter_map(|n| serde_json::to_value(n).ok())
            .collect(),
        edges: res
            .subgraph
            .edges
            .iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .collect(),
        evidence_chunk_ids: res.evidence_chunk_ids,
        shortest_path: res
            .shortest_path
            .as_ref()
            .and_then(|p| serde_json::to_value(p).ok()),
    }))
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
    // S20: Require subject ownership or authorized admin/custom authorizer before erasing data.
    if !state.authorizer.can_erase_subject(&principal, &subject_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "ERASE_FORBIDDEN",
            "cannot erase personal data belonging to another subject without authorization",
        ));
    }
    let tenant_id = principal.tenant_id;

    #[cfg(feature = "gov-vn")]
    {
        let svc = rago_gov_vn::RightToErasureService::new(
            Arc::clone(&state.storage),
            state.vector_store.clone(),
            Arc::clone(&state.audit_exporter),
        );
        let (mut report, cert) = svc.erase_subject(&tenant_id, &subject_id).await?;
        if let Some(engine) = &state.knowledge_engine {
            report.vectors_deleted += engine.erase_subject(&tenant_id, &subject_id).await?;
        }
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
            report.vectors_deleted += vs.delete_by_subject(&tenant_id, &subject_id).await?;
        }
        if let Some(engine) = &state.knowledge_engine {
            report.vectors_deleted += engine.erase_subject(&tenant_id, &subject_id).await?;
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
    verify_gateway_hmac(
        &state.gateway_bridge,
        &state.webhook_nonces,
        &channel_id,
        &headers,
        &body,
    )
    .await?;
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
    verify_gateway_hmac(
        &state.gateway_bridge,
        &state.webhook_nonces,
        &channel_id,
        &headers,
        &body,
    )
    .await?;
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

/// Computes hex-encoded HMAC-SHA256 signature over raw payload bytes (legacy v1).
pub fn sign_gateway_payload(secret: &str, payload: &[u8]) -> Result<String, RagoError> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| RagoError::Internal("invalid HMAC secret key".to_string()))?;
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Computes replay-protected HMAC-SHA256 signature over `"{timestamp}.{nonce}.{payload}"` (S18).
pub fn sign_gateway_payload_v2(
    secret: &str,
    timestamp: i64,
    nonce: &str,
    payload: &[u8],
) -> Result<String, RagoError> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| RagoError::Internal("invalid HMAC secret key".to_string()))?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(nonce.as_bytes());
    mac.update(b".");
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

async fn verify_gateway_hmac(
    cfg: &GatewayBridgeConfig,
    nonce_cache: &RwLock<std::collections::HashMap<String, i64>>,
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

    let ts_hdr = headers
        .get("x-rago-timestamp")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let nonce_hdr = headers
        .get("x-rago-nonce")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (ts_hdr, nonce_hdr) {
        (Some(ts_raw), Some(nonce)) => {
            let ts: i64 = ts_raw.parse().map_err(|_| {
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "INVALID_TIMESTAMP",
                    "malformed X-Rago-Timestamp header",
                )
            })?;
            let now = chrono::Utc::now().timestamp();
            let skew = cfg.max_timestamp_skew_secs.max(1);
            if (now - ts).abs() > skew {
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "EXPIRED_TIMESTAMP",
                    "webhook timestamp outside allowed replay window",
                ));
            }

            let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "HMAC_ERROR",
                    "failed initializing HMAC verifier",
                )
            })?;
            mac.update(ts_raw.as_bytes());
            mac.update(b".");
            mac.update(nonce.as_bytes());
            mac.update(b".");
            mac.update(body);
            mac.verify_slice(&provided).map_err(|_| {
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "INVALID_SIGNATURE",
                    "gateway HMAC signature verification failed",
                )
            })?;

            // S18: Atomically check & record `(channel_id, nonce)` so replayed webhooks fail closed!
            let replay_key = format!("{channel_id}:{nonce}");
            let mut guard = nonce_cache.write().await;
            if guard.len() > 8192 {
                guard.retain(|_, seen_ts| (now - *seen_ts).abs() <= skew);
            }
            if let Some(prev_ts) = guard.get(&replay_key)
                && (now - *prev_ts).abs() <= skew
            {
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "REPLAY_DETECTED",
                    "webhook nonce already used",
                ));
            }
            guard.insert(replay_key, now);
            Ok(())
        }
        (None, None) if cfg.allow_legacy_body_only_hmac => {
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
        _ => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "MISSING_REPLAY_HEADERS",
            "missing required X-Rago-Timestamp and X-Rago-Nonce headers",
        )),
    }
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
    completed_at: Arc<RwLock<Option<Instant>>>,
) {
    let mut paused = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(evt) => {
                if matches!(evt, RunEvent::RunPaused { .. }) {
                    paused = true;
                }
                let terminal = is_terminal_event(&evt);
                history.write().await.push(evt.clone());
                let _ = tx.send(evt);
                if terminal {
                    break;
                }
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
    // #95: Only mark completed_at when the run actually finished/failed (not while paused awaiting HITL).
    if !paused {
        *completed_at.write().await = Some(Instant::now());
    }
}
