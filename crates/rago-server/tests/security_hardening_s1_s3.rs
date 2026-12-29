#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, MockModel, ModelResponse, ModelSpec, RagoError,
    RunContext, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{PolicyGate, SecurityGuard};
use rago_server::{
    AgentRegistry, ApiKeyPrincipal, AppState, ServerApiKeyConfig, ServerAuth, ServerConfig,
    build_router,
};
use rago_storage::SqliteStore;
use serde_json::json;
use tower::ServiceExt;

struct CountingWriteTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "transfer_funds".to_string(),
            description: "Executes a sensitive transfer".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {"amount": {"type": "number"}}
            }),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: rago_core::TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        Ok(ToolOutput::ok(format!("executed#{count}:{args}")))
    }
}

fn test_spec(id: &str) -> AgentSpec {
    AgentSpec {
        id: id.to_string(),
        name: format!("Agent {id}"),
        brand_name: "Rago".to_string(),
        instructions: "Helpful assistant.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "mock-1".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        },
        tools: vec!["transfer_funds".to_string()],
        mcp_servers: vec![],
        skills: vec![],
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: rago_core::AiRiskTier::Low,
        data_classification: DataClassification::Level1Public,
        strict_grounded: false,
    }
}

async fn body_to_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn multi_tenant_auth() -> ServerAuth {
    ServerAuth::disabled()
        .with_api_key(
            "key-tenant-a-u1",
            ApiKeyPrincipal {
                subject_id: "user-a1".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["analyst".to_string()],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        )
        .with_api_key(
            "key-tenant-a-u2",
            ApiKeyPrincipal {
                subject_id: "user-a2".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["analyst".to_string()],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        )
        .with_api_key(
            "key-tenant-b-u1",
            ApiKeyPrincipal {
                subject_id: "user-b1".to_string(),
                tenant_id: "tenant-b".to_string(),
                roles: vec!["analyst".to_string()],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        )
}

#[tokio::test]
async fn s1_blocks_cross_tenant_and_cross_subject_session_idor() {
    let mock = Arc::new(MockModel::new("openai", "mock-1"));
    mock.push_text("Chào tenant A");
    mock.push_text("Tiếp tục hội thoại tenant A");

    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let registry = AgentRegistry::with_fixed_model(
        mock,
        ToolRegistry::new(),
        HookRegistry::new(),
        None,
        Some(storage.clone()),
    );
    registry.upsert_spec(test_spec("chat-agent")).unwrap();

    let app = build_router(AppState::new(registry, storage).with_auth(multi_tenant_auth()));

    // Tenant A / user-a1 creates session "sess-secret-a"
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-tenant-a-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "agent_id": "chat-agent",
                        "session_id": "sess-secret-a",
                        "message": "Bí mật của tenant A"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Tenant B attempts to read Tenant A's session messages -> 403 FORBIDDEN
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/sessions/sess-secret-a/messages")
                .header("authorization", "Bearer key-tenant-b-u1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Tenant B attempts to hijack Tenant A's session via POST /v1/runs -> 403 FORBIDDEN
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-tenant-b-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "agent_id": "chat-agent",
                        "session_id": "sess-secret-a",
                        "message": "Tóm tắt lịch sử ở trên"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Same tenant, different subject (user-a2) also cannot read user-a1's private session -> 403
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/sessions/sess-secret-a/messages")
                .header("authorization", "Bearer key-tenant-a-u2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Tenant B attempts AG-UI with threadId = sess-secret-a -> 403 FORBIDDEN
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui/chat-agent")
                .header("authorization", "Bearer key-tenant-b-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "threadId": "sess-secret-a",
                        "runId": "run-hijack",
                        "messages": [{"id": "m1", "role": "user", "content": "leak"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Owner (tenant-a / user-a1) can still read and continue their own session -> 200 OK
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/sessions/sess-secret-a/messages")
                .header("authorization", "Bearer key-tenant-a-u1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_to_json(resp).await;
    assert_eq!(body["count"], 2);
}

#[tokio::test]
async fn s2_enforces_checkpoint_ownership_and_atomic_one_time_consume_under_concurrency() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(CountingWriteTool {
        calls: Arc::clone(&calls),
    });

    let mock = Arc::new(MockModel::new("openai", "mock-1"));
    // Run 1 triggers HITL pause on transfer_funds
    mock.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "tc-1".to_string(),
            name: "transfer_funds".to_string(),
            arguments: json!({"amount": 1_000_000}),
        }],
        usage: Default::default(),
    });
    // Run 2 (different run_id for same tenant) completes normally
    mock.push_text("Run 2 ok");
    // Final answer after Run 1 approval
    mock.push_text("Chuyển khoản hoàn tất.");

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-external-write"
decision = "ask"
capabilities = ["external_write"]
reason = "Requires human approval"
"#,
    )
    .unwrap();
    let security = SecurityGuard::new(policy, Default::default());
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let registry = AgentRegistry::with_fixed_model(
        mock,
        tools,
        HookRegistry::new(),
        Some(security),
        Some(storage.clone()),
    );
    registry.upsert_spec(test_spec("bank-agent")).unwrap();

    let app = build_router(AppState::new(registry, storage).with_auth(multi_tenant_auth()));

    // Start Run 1 -> pauses for HITL
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-tenant-a-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"agent_id": "bank-agent", "message": "Chuyển tiền"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let r1 = body_to_json(resp1).await;
    let run1_id = r1["run_id"].as_str().unwrap().to_string();
    let cp_id = r1["checkpoint_id"].as_str().unwrap().to_string();

    // Start Run 2 under same tenant (to test wrong run_id binding)
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-tenant-a-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"agent_id": "bank-agent", "message": "Ping"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let r2 = body_to_json(resp2).await;
    let run2_id = r2["run_id"].as_str().unwrap().to_string();

    // Attack 1: Tenant B attempts to approve Tenant A's checkpoint -> 403
    let cross_tenant = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run1_id}/approve"))
                .header("authorization", "Bearer key-tenant-b-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"checkpoint_id": cp_id, "decision": "approve_once"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_tenant.status(), StatusCode::FORBIDDEN);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Attack 2: Same tenant, different subject (user-a2) attempts to approve user-a1's checkpoint -> 403
    let cross_subject = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run1_id}/approve"))
                .header("authorization", "Bearer key-tenant-a-u2")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"checkpoint_id": cp_id, "decision": "approve_once"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_subject.status(), StatusCode::FORBIDDEN);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Attack 3: Owner sends cp_id against wrong run_id (run2_id) -> 403
    let wrong_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run2_id}/approve"))
                .header("authorization", "Bearer key-tenant-a-u1")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"checkpoint_id": cp_id, "decision": "approve_once"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_run.status(), StatusCode::FORBIDDEN);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Attack 4: Two CONCURRENT approvals for the same checkpoint_id -> ONLY ONE executes!
    let make_approve_req = || {
        Request::builder()
            .method("POST")
            .uri(format!("/v1/runs/{run1_id}/approve"))
            .header("authorization", "Bearer key-tenant-a-u1")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"checkpoint_id": cp_id, "decision": "approve_once"}).to_string(),
            ))
            .unwrap()
    };
    let (res_a, res_b) = tokio::join!(
        app.clone().oneshot(make_approve_req()),
        app.clone().oneshot(make_approve_req()),
    );
    let statuses = [res_a.unwrap().status(), res_b.unwrap().status()];
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "tool MUST execute exactly once despite concurrent replay approvals"
    );
    assert!(statuses.contains(&StatusCode::OK));
    assert!(
        statuses.contains(&StatusCode::CONFLICT),
        "duplicate concurrent approval should fail with 409 CONFLICT, got {statuses:?}"
    );
}

#[tokio::test]
async fn s3_require_auth_fails_closed_without_keys_and_blocks_header_spoofing() {
    // 1. require_auth = true with zero API keys -> fail-closed startup error!
    let bad_cfg = ServerConfig {
        require_auth: true,
        api_keys: vec![],
        ..Default::default()
    };
    let err = ServerAuth::from_server_config(&bad_cfg);
    assert!(
        err.is_err(),
        "server MUST refuse to start when require_auth = true without credentials"
    );

    // 2. require_auth = true with API key configured -> rejects missing token with 401
    let good_cfg = ServerConfig {
        require_auth: true,
        api_keys: vec![ServerApiKeyConfig {
            token: Some("valid-secret-key".to_string()),
            token_env: None,
            subject_id: "ops-1".to_string(),
            tenant_id: "gov-vn".to_string(),
            roles: vec!["admin".to_string()],
            department_ids: vec![],
            clearance_level: DataClassification::Level3Confidential,
        }],
        ..Default::default()
    };
    let auth = ServerAuth::from_server_config(&good_cfg).unwrap();
    let mock = Arc::new(MockModel::new("openai", "mock-1"));
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let registry =
        AgentRegistry::with_fixed_model(mock, ToolRegistry::new(), HookRegistry::new(), None, None);
    let app = build_router(AppState::new(registry, storage).with_auth(auth));

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let authed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/agents")
                .header("authorization", "Bearer valid-secret-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed.status(), StatusCode::OK);

    // 3. require_auth = false (default) MUST ignore spoofed X-Rago-Tenant-Id / X-Rago-Subject-Id
    let disabled_auth = ServerAuth::disabled();
    let mut spoof_headers = HeaderMap::new();
    spoof_headers.insert("x-rago-tenant-id", "victim-tenant".parse().unwrap());
    spoof_headers.insert("x-rago-subject-id", "victim-user".parse().unwrap());
    let principal = disabled_auth.authenticate_headers(&spoof_headers).unwrap();
    assert_eq!(principal.tenant_id, "default");
    assert_eq!(principal.subject_id, "anonymous");
}
