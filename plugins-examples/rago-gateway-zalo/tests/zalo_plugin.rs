#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rago::{
    Agent, AgentSpec, AuditSink, DeltaCoalescerConfig, GatewayHost, GatewayPlugin, GatewayRuntime,
    HookRegistry, MockModel, ModelResponse, NoOpAuditExporter, PolicyGate, RagoError, RunContext,
    SecurityGuard, SqliteStore, Storage, TaintLevel, TokenUsage, Tool, ToolCallRequest,
    ToolCapability, ToolDefinition, ToolOutput, ToolRegistry,
};
use rago_gateway_zalo::{
    ZaloOaGatewayConfig, ZaloOaGatewayPlugin, compute_zalo_webhook_mac, parse_zalo_webhook,
};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct WriteStub {
    writes: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteStub {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "submit_form".to_string(),
            description: "Submit administrative form".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "doc_id": { "type": "string" } },
                "required": ["doc_id"],
                "additionalProperties": false
            }),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("Submitted {}", args["doc_id"])))
    }
}

#[tokio::test]
async fn zalo_plugin_verifies_mac_and_completes_hitl_deny_with_feedback_over_wiremock() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v3.0/oa/message/cs"))
        .and(header("access_token", "OA_TOKEN_VN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": 0,
            "message": "Success",
            "data": { "message_id": "m_1" }
        })))
        .mount(&server)
        .await;

    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(WriteStub {
        writes: Arc::clone(&writes),
    });

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-external"
decision = "ask"
capabilities = ["external_write"]
"#,
    )
    .unwrap();
    let sec = SecurityGuard::new(
        policy,
        AuditSink::new(
            Some(Arc::clone(&store) as Arc<dyn Storage>),
            Arc::new(NoOpAuditExporter),
        ),
    );
    let model = Arc::new(MockModel::new("mock", "zalo"));
    model.push_response(ModelResponse {
        text: "Đang gửi hồ sơ...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "submit_form".to_string(),
            arguments: json!({"doc_id": "HS-2026-01"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 18,
            completion_tokens: 12,
            total_tokens: 30,
        },
    });
    model.push_text("Đã hủy gửi hồ sơ HS-2026-01 theo yêu cầu của bạn.");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: zalo_oa_agent
name: "Zalo OA Agent"
instructions: "Hỗ trợ công dân tiếng Việt."
model:
  provider: mock
  model_id: zalo
guardian:
  enabled: true
  mask_pii: true
  canary: true
"#,
    )
    .unwrap();
    let agent = Arc::new(
        Agent::new(spec, model.clone(), reg, HookRegistry::default())
            .with_security(sec)
            .with_storage(store),
    );

    let plugin = Arc::new(
        ZaloOaGatewayPlugin::new(
            ZaloOaGatewayConfig::new("OA_TOKEN_VN", "app_123", "oa_secret_xyz")
                .with_api_base_url(server.uri()),
        )
        .unwrap(),
    );

    // 1. Verify Zalo OA SHA-256 webhook MAC signature.
    let raw_webhook = json!({
        "event_name": "user_send_text",
        "sender": { "id": "zalo_user_88" },
        "message": { "msg_id": "mid_01", "text": "Nộp hồ sơ HS-2026-01" }
    });
    let raw_str = serde_json::to_string(&raw_webhook).unwrap();
    let valid_sig = compute_zalo_webhook_mac("app_123", &raw_str, "1700000000", "oa_secret_xyz");
    assert!(plugin.verify_signature(&raw_str, "1700000000", &valid_sig));
    assert!(!plugin.verify_signature(&raw_str, "1700000000", "mac=tampered"));

    let host = GatewayHost::new(GatewayRuntime::Agent(agent));
    host.register_plugin(
        Arc::clone(&plugin) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::zalo_default(),
    )
    .await;

    // 2. Deliver Zalo message -> triggers HITL button template prompt.
    let ev1 = parse_zalo_webhook(&raw_webhook, "default").unwrap();
    host.handle_event(ev1).await.unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // Extract checkpoint_id from the Zalo OA button template sent to wiremock.
    let reqs = server.received_requests().await.unwrap();
    let prompt_req = reqs
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("hitl:once:"))
        .expect("expected Zalo OA approval prompt");
    let body_json: serde_json::Value = serde_json::from_slice(&prompt_req.body).unwrap();
    let payload_btn = body_json
        .pointer("/message/attachment/payload/buttons/0/payload")
        .and_then(|v| v.as_str())
        .unwrap();
    let cp_id = payload_btn.strip_prefix("hitl:once:").unwrap().to_string();

    // 3. Citizen denies with feedback via `/deny <cp> Sai mã hồ sơ`!
    let deny_webhook = json!({
        "event_name": "user_send_text",
        "sender": { "id": "zalo_user_88" },
        "message": { "msg_id": "mid_02", "text": format!("/deny {cp_id} Sai mã hồ sơ") }
    });
    let ev2 = parse_zalo_webhook(&deny_webhook, "default").unwrap();
    host.handle_event(ev2).await.unwrap();

    // Form was NEVER submitted, and LLM received the citizen's exact denial guidance!
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let second_turn = format!("{:?}", model.recorded_requests()[1].messages);
    assert!(second_turn.contains("Sai mã hồ sơ"));
}
