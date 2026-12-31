#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, KnowledgeRetriever, Member, MockModel,
    ModelPricing, ModelResponse, ModelSpec, RagoError, RetrievedContext, RunContext, RunInput,
    Storage, TokenUsage, Tool, ToolCallRequest, ToolDefinition, ToolOutput,
};
use rago_server::{AgentRegistry, ApiKeyPrincipal, AppState, ServerAuth, build_router};
use rago_storage::SqliteStore;
use serde_json::json;
use tempfile::tempdir;
use tower::ServiceExt;

struct PingTool;

#[async_trait]
impl Tool for PingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "ping_service".to_string(),
            description: "Pings an internal service".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![],
            default_taint: Default::default(),
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok("pong"))
    }
}

struct ExternalHttpRagMock;

#[async_trait]
impl KnowledgeRetriever for ExternalHttpRagMock {
    async fn retrieve(
        &self,
        ctx: &RunContext,
        query: &str,
    ) -> Result<Vec<RetrievedContext>, RagoError> {
        let mut meta = BTreeMap::new();
        meta.insert("tenant".to_string(), json!(ctx.tenant_id));
        meta.insert("matched_query".to_string(), json!(query));
        Ok(vec![RetrievedContext {
            content: "Theo Điều 18 Luật Trí tuệ nhân tạo 134/2025/QH15, thời hạn báo cáo sự cố nghiêm trọng là 72 giờ kể từ khi phát hiện.".to_string(),
            source_id: "ext-rag://law-134/art-18".to_string(),
            title: Some("Luật AI 134/2025/QH15 — Điều 18".to_string()),
            score: Some(0.96),
            data_classification: DataClassification::Level3Confidential,
            metadata: meta,
        }])
    }
}

fn spec_with_pricing(id: &str) -> AgentSpec {
    AgentSpec {
        id: id.to_string(),
        name: format!("Agent {id}"),
        brand_name: "Rago".to_string(),
        instructions: "Bạn là trợ lý pháp chế chính xác.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "qwen-72b".to_string(),
            pricing: Some(ModelPricing::new(2.0, 6.0)),
            ..Default::default()
        },
        tools: vec![],
        mcp_servers: vec![],
        skills: vec![],
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: Default::default(),
        data_classification: DataClassification::Level1Public,
        strict_grounded: false,
        ..Default::default()
    }
}

async fn body_to_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn issue1_5_persists_runs_history_across_restart_and_enforces_tenant_isolation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("runs_history.db");

    let mock = Arc::new(MockModel::new("openai", "qwen-72b"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "ping_service".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
        },
    });
    mock.push_response(ModelResponse {
        thinking: None,
        text: "Dịch vụ hoạt động bình thường.".to_string(),
        tool_calls: vec![],
        usage: TokenUsage {
            prompt_tokens: 200,
            completion_tokens: 100,
            total_tokens: 300,
        },
    });

    let mut tools = ToolRegistry::new();
    tools.register(PingTool);

    let auth = ServerAuth::disabled()
        .with_api_key(
            "key-a",
            ApiKeyPrincipal {
                subject_id: "alice".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec![],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        )
        .with_api_key(
            "key-b",
            ApiKeyPrincipal {
                subject_id: "bob".to_string(),
                tenant_id: "tenant-b".to_string(),
                roles: vec![],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        );

    // Phase 1: run agent on server instance #1 backed by file SQLite
    let run_id = {
        let store1 = Arc::new(SqliteStore::connect_file(&db_path).await.unwrap());
        let reg1 = AgentRegistry::with_fixed_model(
            mock.clone(),
            tools.clone(),
            HookRegistry::new(),
            None,
            Some(store1.clone()),
        );
        reg1.upsert_spec(spec_with_pricing("ops-agent")).unwrap();
        let app1 = build_router(AppState::new(reg1, store1).with_auth(auth.clone()));

        let resp = app1
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/runs")
                    .header("authorization", "Bearer key-a")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "agent_id": "ops-agent",
                            "session_id": "sess-ops-1",
                            "message": "Kiểm tra dịch vụ"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_to_json(resp).await["run_id"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // Phase 2: simulate FULL SERVER RESTART by opening a brand new SqliteStore + AppState!
    let store2 = Arc::new(SqliteStore::connect_file(&db_path).await.unwrap());
    let reg2 = AgentRegistry::with_fixed_model(
        mock,
        tools,
        HookRegistry::new(),
        None,
        Some(store2.clone()),
    );
    let app2 = build_router(AppState::new(reg2, store2.clone()).with_auth(auth));

    // Tenant A can list and inspect the persisted run after restart!
    let list_resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/runs?session_id=sess-ops-1")
                .header("authorization", "Bearer key-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body = body_to_json(list_resp).await;
    assert_eq!(list_body["count"], 1);
    assert_eq!(list_body["runs"][0]["run_id"], run_id);

    let detail_resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/runs/{run_id}"))
                .header("authorization", "Bearer key-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail = body_to_json(detail_resp).await;
    assert_eq!(detail["status"], "completed");
    assert_eq!(detail["model_id"], "qwen-72b");
    assert_eq!(detail["usage"]["total_tokens"], 450);
    assert!(detail["cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(detail["tools_used"], json!(["ping_service"]));

    // Tenant B MUST NOT see Tenant A's run (403 FORBIDDEN on detail, 0 count on list)
    let forbidden = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/runs/{run_id}"))
                .header("authorization", "Bearer key-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    let b_list = app2
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-b")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_to_json(b_list).await["count"], 0);

    // Also verify direct Storage::get_run returns full typed RunRecord
    let direct = store2.get_run(&run_id).await.unwrap().unwrap();
    assert_eq!(direct.status, "completed");
    assert_eq!(direct.usage.total_tokens, 450);
}

#[tokio::test]
async fn issue1_6_external_knowledge_retriever_injects_public_rag_context_and_citations() {
    let mock = Arc::new(MockModel::new("openai", "qwen-72b"));
    // Model quotes the retrieved passage verbatim — MUST NOT be blocked by NgramLeakGuard!
    mock.push_text(
        "Theo Điều 18 Luật Trí tuệ nhân tạo 134/2025/QH15, thời hạn báo cáo sự cố nghiêm trọng là 72 giờ kể từ khi phát hiện.",
    );

    let agent = Agent::new(
        spec_with_pricing("rag-ext-agent"),
        mock.clone(),
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_retriever(Arc::new(ExternalHttpRagMock));

    let out = agent
        .run(
            RunContext::new().with_tenant_id("gov-vn"),
            RunInput::new("Thời hạn báo cáo sự cố theo Điều 18 là bao lâu?"),
        )
        .await
        .unwrap();

    assert!(out.text.contains("72 giờ"));
    // Retrieved content reaches the model with the question, never through the instructions (#123)
    let req = &mock.recorded_requests()[0];
    let question = req.messages.last().unwrap().text_content();
    assert!(question.contains("ext-rag://law-134/art-18"));
    assert!(question.ends_with("Thời hạn báo cáo sự cố theo Điều 18 là bao lâu?"));
    let inst = req.instructions.as_deref().unwrap();
    assert!(!inst.contains("ext-rag://"));

    // Verify citations & HWM classification propagated cleanly to RunOutput.metadata!
    let cits = out
        .metadata
        .get("rago.retrieved_citations")
        .and_then(|v| v.as_array())
        .expect("expected retrieved citations in RunOutput.metadata");
    assert_eq!(cits.len(), 1);
    assert_eq!(cits[0]["source_id"], "ext-rag://law-134/art-18");
    assert_eq!(out.metadata["rago.data_classification"], 3);
}
