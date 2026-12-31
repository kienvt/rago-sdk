#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, Message, MockModel, ModelResponse, ModelSpec,
    RagoError, RunContext, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_knowledge::{InMemoryVectorStore, VectorRecord, VectorStore};
use rago_security::{PolicyGate, SecurityGuard};
use rago_server::{
    AgentRegistry, ApiKeyPrincipal, AppState, GatewayBridgeConfig, ServerAuth, build_router,
};
use rago_storage::SqliteStore;
use serde_json::json;
use tempfile::tempdir;
use tower::ServiceExt;

struct DangerousWriteTool;

#[async_trait]
impl Tool for DangerousWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "deploy_config".to_string(),
            description: "Writes production config".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"env": {"type": "string"}}}),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: rago_core::TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(format!("deployed: {args}")))
    }
}

fn sample_spec(id: &str) -> AgentSpec {
    AgentSpec {
        id: id.to_string(),
        name: format!("Agent {id}"),
        brand_name: "Rago Platform".to_string(),
        instructions: "Bạn là trợ lý nền tảng AI.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "mock-1".to_string(),
            ..Default::default()
        },
        tools: vec!["deploy_config".to_string()],
        mcp_servers: vec![],
        skills: vec![],
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: rago_core::AiRiskTier::Low,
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
async fn server_rest_sse_auth_openapi_hot_reload_hitl_erasure_and_gateway_bridge() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let vectors = Arc::new(InMemoryVectorStore::new());

    let mock = MockModel::new("openai", "mock-1");
    // 1. Streaming run response
    mock.push_text("Xin chào từ SSE stream!");
    // 2. HITL run turn 1 -> calls deploy_config (policy = Ask -> pauses!)
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "call-1".to_string(),
            name: "deploy_config".to_string(),
            arguments: json!({"env": "staging"}),
        }],
        usage: Default::default(),
    });
    // 3. HITL resumed turn 2 -> final confirmation
    mock.push_text("Đã triển khai cấu hình thành công sau khi phê duyệt.");
    // 4. Gateway webhook bridge turn
    mock.push_text("Phản hồi qua Gateway Webhook Bridge!");
    let model = Arc::new(mock);

    let mut tools = ToolRegistry::new();
    tools.register(DangerousWriteTool);

    let policy_toml = r#"
default_decision = "allow"
[[rules]]
id = "ask-write"
decision = "ask"
capabilities = ["write_fs"]
"#;
    let gate = PolicyGate::from_toml_str(policy_toml).unwrap();
    let security = SecurityGuard::new(gate, rago_security::AuditSink::default());

    let registry = AgentRegistry::with_fixed_model(
        model,
        tools,
        HookRegistry::new(),
        Some(security),
        Some(storage.clone()),
    );

    // Hot-reload initial agent from temporary spec directory!
    let spec_dir = tempdir().unwrap();
    let yaml = serde_yaml_ng::to_string(&sample_spec("hot-agent")).unwrap();
    std::fs::write(spec_dir.path().join("hot-agent.yaml"), yaml).unwrap();
    assert_eq!(registry.reload_from_dir(spec_dir.path()).unwrap(), 1);

    let auth = ServerAuth::disabled().with_api_key(
        "rago-key-tenant-a",
        ApiKeyPrincipal {
            subject_id: "admin-a".to_string(),
            tenant_id: "tenant-a".to_string(),
            roles: vec!["admin".to_string()],
            department_ids: vec!["ops".to_string()],
            clearance_level: DataClassification::Level3Confidential,
        },
    );

    let bridge_cfg = GatewayBridgeConfig {
        channel_secrets: BTreeMap::from([(
            "ext-chat".to_string(),
            "bridge-secret-123".to_string(),
        )]),
        ..GatewayBridgeConfig::default()
    };

    let state = AppState::new(registry, storage.clone())
        .with_vector_store(vectors.clone())
        .with_auth(auth)
        .with_gateway_bridge(bridge_cfg)
        .with_profile("gov-vn");
    let app = build_router(state);

    // 1. Healthz & OpenAPI JSON work without auth.
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let h_json = body_to_json(health).await;
    assert_eq!(h_json["profile"], "gov-vn");
    assert_eq!(h_json["agents_loaded"], 1);

    let openapi = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(openapi.status(), StatusCode::OK);
    let oa_json = body_to_json(openapi).await;
    assert!(oa_json["paths"]["/v1/runs"].is_object());
    assert!(oa_json["paths"]["/v1/subjects/{id}"].is_object());

    // 2. Auth rejects missing bearer token with 401.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 3. POST /v1/agents upserts a second agent live into ArcSwap.
    let upsert_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/agents")
                .header("authorization", "Bearer rago-key-tenant-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&sample_spec("platform-agent")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upsert_resp.status(), StatusCode::OK);

    // 4. POST /v1/runs (stream = true) + GET /v1/runs/{id}/stream SSE.
    let run_stream_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer rago-key-tenant-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "agent_id": "platform-agent",
                        "message": "Chào server!",
                        "stream": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run_stream_resp.status(), StatusCode::OK);
    let run_json = body_to_json(run_stream_resp).await;
    let stream_url = run_json["stream_url"].as_str().unwrap().to_string();

    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&stream_url)
                .header("authorization", "Bearer rago-key-tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_bytes = to_bytes(sse_resp.into_body(), usize::MAX).await.unwrap();
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(
        sse_text.contains("Xin chào từ SSE stream!"),
        "SSE body: {sse_text}"
    );

    // 5. HITL Pause + POST /v1/runs/{id}/approve Resume!
    let hitl_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer rago-key-tenant-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "agent_id": "platform-agent",
                        "message": "Deploy staging config",
                        "stream": false
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hitl_run.status(), StatusCode::OK);
    let hitl_json = body_to_json(hitl_run).await;
    assert_eq!(hitl_json["status"], "paused_approval_required");
    let run_id = hitl_json["run_id"].as_str().unwrap();
    let cp_id = hitl_json["checkpoint_id"].as_str().unwrap();

    let approve_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run_id}/approve"))
                .header("authorization", "Bearer rago-key-tenant-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "checkpoint_id": cp_id,
                        "decision": "approve_once"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(approve_resp.status(), StatusCode::OK);
    let approved_json = body_to_json(approve_resp).await;
    assert_eq!(approved_json["status"], "completed");
    assert!(
        approved_json["text"]
            .as_str()
            .unwrap()
            .contains("thành công")
    );

    // 6. DELETE /v1/subjects/{id} erases BOTH SQLite + VectorStore!
    storage
        .append_message_with_subject(
            "s-er",
            "tenant-a",
            Some("subj-99"),
            &Message::user("Thông tin cá nhân cần xóa"),
        )
        .await
        .unwrap();
    vectors
        .upsert(vec![VectorRecord {
            id: "vec-99".to_string(),
            doc_id: "doc-99".to_string(),
            text: "Hồ sơ cá nhân".to_string(),
            embedding: vec![1.0, 0.0],
            metadata: BTreeMap::from([
                ("tenant_id".to_string(), json!("tenant-a")),
                ("subject_id".to_string(), json!("subj-99")),
            ]),
        }])
        .await
        .unwrap();

    let erase_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/subjects/subj-99")
                .header("authorization", "Bearer rago-key-tenant-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(erase_resp.status(), StatusCode::OK);
    let erase_json = body_to_json(erase_resp).await;
    assert_eq!(erase_json["messages_deleted"], 1);
    assert_eq!(erase_json["vectors_deleted"], 1);
    assert!(vectors.is_empty());

    // 7. Polyglot Gateway Webhook Bridge verifies HMAC-SHA256!
    let gw_payload = serde_json::to_vec(&json!({
        "agent_id": "hot-agent",
        "external_chat_id": "chat-42",
        "external_user_id": "u-7",
        "text": "Xin chào từ Python Gateway"
    }))
    .unwrap();

    // Missing/invalid signature -> 401
    let bad_gw = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/gateways/ext-chat/webhook")
                .header("x-rago-signature", "deadbeef")
                .body(Body::from(gw_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_gw.status(), StatusCode::UNAUTHORIZED);

    // Valid replay-protected HMAC-SHA256 v2 signature -> 200 (S18)
    let ts = chrono::Utc::now().timestamp();
    let nonce = "nonce-unique-1";
    let sig =
        rago_server::sign_gateway_payload_v2("bridge-secret-123", ts, nonce, &gw_payload).unwrap();
    let ok_gw = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/gateways/ext-chat/webhook")
                .header("x-rago-timestamp", ts.to_string())
                .header("x-rago-nonce", nonce)
                .header("x-rago-signature", &sig)
                .body(Body::from(gw_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_gw.status(), StatusCode::OK);
    let gw_json = body_to_json(ok_gw).await;
    assert_eq!(gw_json["text"], "Phản hồi qua Gateway Webhook Bridge!");

    // Replaying the EXACT same signed webhook MUST be rejected with 401 (S18)!
    let replay_gw = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/gateways/ext-chat/webhook")
                .header("x-rago-timestamp", ts.to_string())
                .header("x-rago-nonce", nonce)
                .header("x-rago-signature", &sig)
                .body(Body::from(gw_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay_gw.status(), StatusCode::UNAUTHORIZED);

    // Expired timestamp (> 300s old) MUST be rejected with 401 (S18)!
    let old_ts = ts - 600;
    let old_sig = rago_server::sign_gateway_payload_v2(
        "bridge-secret-123",
        old_ts,
        "nonce-old-1",
        &gw_payload,
    )
    .unwrap();
    let expired_gw = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/gateways/ext-chat/webhook")
                .header("x-rago-timestamp", old_ts.to_string())
                .header("x-rago-nonce", "nonce-old-1")
                .header("x-rago-signature", old_sig)
                .body(Body::from(gw_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(expired_gw.status(), StatusCode::UNAUTHORIZED);
}
