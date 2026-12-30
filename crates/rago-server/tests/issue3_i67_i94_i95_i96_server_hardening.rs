#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, MockModel, ModelResponse, NoOpAuditExporter,
    RagoError, RunContext, SkillCatalog, TaintLevel, TokenUsage, Tool, ToolCallRequest,
    ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_server::{AgentRegistry, ApiKeyPrincipal, AppState, ServerAuth, build_router};
use rago_storage::SqliteStore;
use serde_json::json;
use tower::ServiceExt;

struct MockSkillCatalog;

impl SkillCatalog for MockSkillCatalog {
    fn has_skill(&self, name: &str) -> bool {
        name == "vn-legal-citation"
    }

    fn prompt_summary_for(&self, names: &[String]) -> Option<String> {
        if names.iter().any(|n| n == "vn-legal-citation") {
            Some("[SKILL:vn-legal-citation] Always cite Điều/Khoản accurately.".to_string())
        } else {
            None
        }
    }
}

#[tokio::test]
async fn i67_server_agent_registry_validates_and_injects_declared_skills() {
    let model = Arc::new(MockModel::new("mock", "m1"));
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let registry = AgentRegistry::with_fixed_model(
        model,
        ToolRegistry::new(),
        HookRegistry::new(),
        None,
        Some(store),
    )
    .with_skill_catalog(Arc::new(MockSkillCatalog));

    // Unknown skill MUST be rejected fail-closed!
    let bad_spec = AgentSpec::from_yaml_str(
        r#"
id: bad-skill-agent
name: "Bad"
instructions: "Base"
model:
  provider: mock
  model_id: m1
skills:
  - nonexistent-skill
"#,
    )
    .unwrap();
    assert!(
        registry.upsert_spec(bad_spec).is_err(),
        "i67: unknown skill must be rejected by AgentRegistry"
    );

    // Valid skill MUST be accepted AND prompt summary injected into agent instructions!
    let good_spec = AgentSpec::from_yaml_str(
        r#"
id: good-skill-agent
name: "Good"
instructions: "Base instructions."
model:
  provider: mock
  model_id: m1
skills:
  - vn-legal-citation
"#,
    )
    .unwrap();
    registry.upsert_spec(good_spec).unwrap();
    let live = registry.get("good-skill-agent").unwrap();
    assert!(
        live.agent
            .spec()
            .instructions
            .contains("[SKILL:vn-legal-citation]"),
        "i67: skill prompt summary must be injected into Agent instructions; got: {}",
        live.agent.spec().instructions
    );
}

struct ApprovalTool;

#[async_trait]
impl Tool for ApprovalTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "transfer_funds".to_string(),
            description: "Transfer funds".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok("transfer_complete"))
    }
}

#[tokio::test]
async fn i95_approve_run_survives_server_restart_via_durable_storage_checkpoint() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-transfer"
capabilities = ["external_write"]
decision = "ask"
reason = "Confirm transfer"
"#,
    )
    .unwrap();
    let audit = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let mut tools = ToolRegistry::new();
    tools.register(ApprovalTool);

    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "transfer_funds".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model.push_text("Transfer approved and finalized!");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: finance-95
name: "Finance 95"
instructions: "Process transfers."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#,
    )
    .unwrap();

    let reg1 = AgentRegistry::with_fixed_model(
        model.clone(),
        tools.clone(),
        HookRegistry::new(),
        Some(SecurityGuard::new(policy.clone(), audit.clone())),
        Some(store.clone()),
    );
    reg1.upsert_spec(spec.clone()).unwrap();
    let auth = ServerAuth::disabled().with_api_key(
        "key-alice",
        ApiKeyPrincipal {
            subject_id: "alice".to_string(),
            tenant_id: "t-bank".to_string(),
            roles: vec!["user".to_string()],
            department_ids: Vec::new(),
            clearance_level: DataClassification::Level2Internal,
        },
    );
    let app1 = build_router(AppState::new(reg1, store.clone()).with_auth(auth.clone()));

    // 1. Start run on server instance #1 -> pauses for HITL.
    let res1 = app1
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-alice")
                .body(Body::from(
                    json!({ "agent_id": "finance-95", "message": "Transfer 100" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    let body1: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let run_id = body1["run_id"].as_str().unwrap().to_string();
    let cp_id = body1["checkpoint_id"].as_str().unwrap().to_string();

    // 2. Simulate FULL SERVER RESTART (or another node in a cluster!): brand-new AppState
    // with EMPTY in-memory `runs` map sharing the same `SqliteStore`!
    let reg2 = AgentRegistry::with_fixed_model(
        model,
        tools,
        HookRegistry::new(),
        Some(SecurityGuard::new(policy, audit)),
        Some(store.clone()),
    );
    reg2.upsert_spec(spec).unwrap();
    let auth2 = auth.with_api_key(
        "key-mallory",
        ApiKeyPrincipal {
            subject_id: "mallory".to_string(),
            tenant_id: "t-other".to_string(),
            roles: vec!["user".to_string()],
            department_ids: Vec::new(),
            clearance_level: DataClassification::Level1Public,
        },
    );
    let app2 = build_router(AppState::new(reg2, store).with_auth(auth2));

    // 2a. Wrong tenant MUST get 403 Forbidden (even when falling back to Storage!).
    let forbidden = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run_id}/approve"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-mallory")
                .body(Body::from(
                    json!({ "checkpoint_id": cp_id, "decision": "approve_once" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // 2b. Authorized owner approves on fresh server instance #2 -> succeeds cleanly!
    let res2 = app2
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run_id}/approve"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer key-alice")
                .body(Body::from(
                    json!({ "checkpoint_id": cp_id, "decision": "approve_once" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res2.status(),
        StatusCode::OK,
        "i95: approve_run must succeed after server restart via durable Storage fallback!"
    );
    let body2: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body2["status"], "completed");
    assert!(
        body2["text"]
            .as_str()
            .unwrap()
            .contains("Transfer approved and finalized!")
    );
}

#[tokio::test]
async fn i96_sse_stream_delivers_all_events_without_losing_terminal_on_high_volume() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let model = Arc::new(MockModel::new("mock", "m1"));
    let big_text = "Chunk ".repeat(250);
    model.push_text(big_text);

    let spec = AgentSpec::from_yaml_str(
        r#"
id: stream-96
name: "Stream 96"
instructions: "Stream long text."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#,
    )
    .unwrap();
    let reg = AgentRegistry::with_fixed_model(
        model,
        ToolRegistry::new(),
        HookRegistry::new(),
        None,
        Some(store.clone()),
    );
    reg.upsert_spec(spec).unwrap();
    let app = build_router(AppState::new(reg, store));

    // Start streaming run
    let start_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "agent_id": "stream-96", "message": "go", "stream": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_res.status(), StatusCode::OK);
    let start_body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(start_res.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let run_id = start_body["run_id"].as_str().unwrap();

    // Subscribe to SSE stream
    let sse_res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/runs/{run_id}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_res.status(), StatusCode::OK);
    let raw = String::from_utf8(
        axum::body::to_bytes(sse_res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    assert!(
        raw.contains("RunCompleted") || raw.contains("run_completed"),
        "i96: SSE stream must deliver terminal RunCompleted event! got len={}",
        raw.len()
    );
    let completed_count = raw.matches("run_completed").count();
    assert_eq!(
        completed_count, 1,
        "i96: RunCompleted must be delivered exactly once without duplicate snapshot/live overlap!"
    );
}
