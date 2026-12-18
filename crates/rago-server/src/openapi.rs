use utoipa::OpenApi;

use crate::routes::{
    AgentSummary, ApproveDecisionDto, ApproveRunRequest, CreateRunRequest, CreateRunResponse,
    ErasureResponse, ErrorBody, GatewayApprovalRequest, GatewayWebhookRequest, HealthResponse,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Rago SDK AI Platform Server API",
        version = "0.1.0",
        description = "Control plane REST/SSE API for multi-tenant Rago Agents, HITL approvals, Right-to-Erasure, and Polyglot External Gateway Webhooks."
    ),
    paths(
        crate::routes::healthz,
        crate::routes::readyz,
        crate::routes::list_agents,
        crate::routes::upsert_agent,
        crate::routes::create_run,
        crate::routes::stream_run,
        crate::routes::approve_run,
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
        ErasureResponse,
        GatewayWebhookRequest,
        GatewayApprovalRequest
    ))
)]
pub struct ApiDoc;
