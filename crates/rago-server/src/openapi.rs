use utoipa::OpenApi;

use crate::routes::{
    AgentSummary, ApproveDecisionDto, ApproveRunRequest, CancelRunResponse, CreateRunRequest,
    CreateRunResponse, ErasureResponse, ErrorBody, GatewayApprovalRequest, GatewayWebhookRequest,
    HealthResponse, IngestDocumentRequest, IngestDocumentResponse, KnowledgeGraphQueryRequest,
    KnowledgeGraphQueryResponse, KnowledgeSearchRequest, KnowledgeSearchResponse,
    KnowledgeTocResponse, RunHistoryResponse, RunMessagesResponse, SessionListResponse,
    SessionMessagesResponse,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Rago SDK AI Platform Server API",
        description = "Control plane REST/SSE API for multi-tenant Rago Agents, HITL approvals, run cancellation, session history, hybrid/graph knowledge base, Right-to-Erasure, and Polyglot External Gateway Webhooks."
    ),
    paths(
        crate::routes::healthz,
        crate::routes::readyz,
        crate::routes::list_agents,
        crate::routes::upsert_agent,
        crate::routes::delete_agent,
        crate::routes::agui_run_dynamic,
        crate::routes::agui_run_targeted,
        crate::routes::list_runs_api,
        crate::routes::get_run_api,
        crate::routes::list_run_messages,
        crate::routes::create_run,
        crate::routes::stream_run,
        crate::routes::approve_run,
        crate::routes::cancel_run,
        crate::routes::list_sessions,
        crate::routes::delete_session,
        crate::routes::list_session_messages,
        crate::routes::ingest_knowledge,
        crate::routes::get_knowledge_toc,
        crate::routes::search_knowledge_api,
        crate::routes::query_knowledge_graph_api,
        crate::routes::erase_subject,
        crate::routes::gateway_webhook_bridge,
        crate::routes::gateway_approval_bridge
    ),
    components(schemas(
        ErrorBody,
        HealthResponse,
        AgentSummary,
        CreateRunRequest,
        CreateRunResponse,
        ApproveDecisionDto,
        ApproveRunRequest,
        CancelRunResponse,
        RunHistoryResponse,
        SessionMessagesResponse,
        SessionListResponse,
        RunMessagesResponse,
        IngestDocumentRequest,
        IngestDocumentResponse,
        KnowledgeTocResponse,
        KnowledgeSearchRequest,
        KnowledgeSearchResponse,
        KnowledgeGraphQueryRequest,
        KnowledgeGraphQueryResponse,
        ErasureResponse,
        GatewayWebhookRequest,
        GatewayApprovalRequest
    ))
)]
pub struct ApiDoc;
