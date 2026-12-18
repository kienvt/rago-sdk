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
use rago_gateway_telegram::{TelegramGatewayConfig, TelegramGatewayPlugin, parse_telegram_update};
use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct WriteStub {
    writes: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteStub {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".to_string(),
            description: "Write file".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("Wrote {}", args["path"])))
    }
}

#[tokio::test]
async fn telegram_plugin_full_wiremock_guardian_hitl_inline_keyboard_and_429_retry() {
    let server = MockServer::start().await;

    // Simulate transient 429 on first sendMessage, then 200 OK on retries.
    Mock::given(method("POST"))
        .and(path("/botTEST_TOKEN/sendMessage"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok": false,
            "parameters": { "retry_after": 1 }
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTEST_TOKEN/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 77 }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTEST_TOKEN/editMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": { "message_id": 77 }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/botTEST_TOKEN/sendChatAction"))
        .and(body_partial_json(json!({"action": "typing"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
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
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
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
    let model = Arc::new(MockModel::new("mock", "tg"));
    model.push_response(ModelResponse {
        text: "Chuẩn bị ghi file...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "write_file".to_string(),
            arguments: json!({"path": "notes.md"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 15,
            completion_tokens: 10,
            total_tokens: 25,
        },
    });
    model.push_text("Hoàn tất ghi notes.md!");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: tg_bot_agent
name: "Telegram Agent"
instructions: "Be helpful"
model:
  provider: mock
  model_id: tg
guardian:
  enabled: true
  mask_pii: true
  canary: true
"#,
    )
    .unwrap();
    let agent = Arc::new(
        Agent::new(spec, model, reg, HookRegistry::default())
            .with_security(sec)
            .with_storage(store),
    );

    let plugin = Arc::new(
        TelegramGatewayPlugin::new(
            TelegramGatewayConfig::new("TEST_TOKEN")
                .with_api_base_url(server.uri())
                .with_webhook_secret("top-secret-webhook"),
        )
        .unwrap(),
    );
    assert!(plugin.verify_secret_token(Some("top-secret-webhook")));
    assert!(!plugin.verify_secret_token(Some("wrong-secret")));

    let host = GatewayHost::new(GatewayRuntime::Agent(agent));
    host.register_plugin(
        Arc::clone(&plugin) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::immediate_for_tests(),
    )
    .await;

    // 1. Incoming Telegram user message triggers Guardian + HITL inline keyboard!
    let tg_msg = json!({
        "update_id": 1001,
        "message": {
            "chat": { "id": 55501 },
            "from": { "id": 9001 },
            "text": "Ghi notes.md cho tôi"
        }
    });
    let ev1 = parse_telegram_update(&tg_msg, "default").unwrap();
    host.handle_event(ev1).await.unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // Extract checkpoint_id from the inline keyboard sent to Telegram wiremock!
    let received = server.received_requests().await.unwrap();
    let approval_req = received
        .iter()
        .find(|r| {
            String::from_utf8_lossy(&r.body).contains("inline_keyboard")
                && String::from_utf8_lossy(&r.body).contains("hitl:once:")
        })
        .expect("expected Telegram inline_keyboard approval prompt");
    let body_json: serde_json::Value = serde_json::from_slice(&approval_req.body).unwrap();
    let cb_data = body_json
        .pointer("/reply_markup/inline_keyboard/0/0/callback_data")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // 2. Simulate Telegram user tapping "✅ Allow Once" button!
    let tg_cb = json!({
        "update_id": 1002,
        "callback_query": {
            "id": "cbq_1",
            "from": { "id": 9001 },
            "message": { "chat": { "id": 55501 } },
            "data": cb_data
        }
    });
    let ev2 = parse_telegram_update(&tg_cb, "default").unwrap();
    host.handle_event(ev2).await.unwrap();

    assert_eq!(writes.load(Ordering::SeqCst), 1);
}
