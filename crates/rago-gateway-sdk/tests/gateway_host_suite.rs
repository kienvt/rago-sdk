#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, MockModel, ModelResponse, NoOpAuditExporter, RagoError, RunContext,
    RunOutput, Storage, TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput,
};
use rago_gateway_sdk::{
    ApprovalDecision, ApprovalPrompt, ChannelTarget, DeltaCoalescerConfig, GatewayError,
    GatewayHost, GatewayPlugin, GatewayPolicy, GatewayRuntime, InboundApproval, InboundEvent,
    InboundMessage, InboundSink, OutboundDelta,
};
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;
use tokio::sync::Mutex;

#[derive(Default)]
struct RecordingPlugin {
    id: String,
    deltas: Arc<Mutex<Vec<(String, OutboundDelta)>>>,
    approvals: Arc<Mutex<Vec<(String, ApprovalPrompt)>>>,
    finals: Arc<Mutex<Vec<(String, String)>>>,
    typing_count: Arc<AtomicUsize>,
}

impl RecordingPlugin {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            ..Self::default()
        }
    }
}

#[async_trait]
impl GatewayPlugin for RecordingPlugin {
    fn channel_id(&self) -> &str {
        &self.id
    }

    async fn start(&self, _sink: InboundSink) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn send_delta(
        &self,
        target: &ChannelTarget,
        delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        self.deltas
            .lock()
            .await
            .push((target.chat_id.clone(), delta.clone()));
        Ok(())
    }

    async fn send_approval_prompt(
        &self,
        target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        self.approvals
            .lock()
            .await
            .push((target.chat_id.clone(), prompt.clone()));
        Ok(())
    }

    async fn send_final(
        &self,
        target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        self.finals
            .lock()
            .await
            .push((target.chat_id.clone(), output.text.clone()));
        Ok(())
    }

    async fn send_typing(&self, _target: &ChannelTarget) -> Result<(), GatewayError> {
        self.typing_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct WriteDocTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteDocTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_doc".to_string(),
            description: "Write a document".to_string(),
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("Written {}", args["path"])))
    }
}

async fn make_guarded_hitl_agent(
    model: Arc<MockModel>,
    writes: Arc<AtomicUsize>,
    store: Arc<SqliteStore>,
) -> Arc<Agent> {
    let mut reg = ToolRegistry::new();
    reg.register(WriteDocTool { calls: writes });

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
    let spec = AgentSpec::from_yaml_str(
        r#"
id: gw_agent
name: "Rago Gateway Agent"
instructions: "Assist users safely."
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: true
  mask_pii: true
  canary: true
"#,
    )
    .unwrap();

    Arc::new(
        Agent::new(spec, model, reg, HookRegistry::default())
            .with_security(sec)
            .with_storage(store),
    )
}

#[tokio::test]
async fn gateway_host_runs_guardian_hitl_approve_and_blocks_cross_chat_spoofing() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(MockModel::new("mock", "gw"));
    model.push_response(ModelResponse {
        thinking: None,
        text: "Đang xử lý yêu cầu của [EMAIL_1]...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "w1".to_string(),
            name: "write_doc".to_string(),
            arguments: json!({"path": "report.md"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 20,
            completion_tokens: 15,
            total_tokens: 35,
        },
    });
    model.push_text("Đã ghi xong report.md thành công!");

    let agent =
        make_guarded_hitl_agent(model.clone(), Arc::clone(&writes), Arc::clone(&store)).await;
    let host = GatewayHost::new(GatewayRuntime::Agent(agent))
        .with_audit_storage(Arc::clone(&store) as Arc<dyn Storage>);

    let tg = Arc::new(RecordingPlugin::new("telegram"));
    host.register_plugin(
        Arc::clone(&tg) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::immediate_for_tests(),
    )
    .await;

    let victim_chat = ChannelTarget::new("telegram", "chat_100").with_user("u_alice");
    host.handle_event(InboundEvent::Message(
        InboundMessage::new(
            victim_chat.clone(),
            "Ghi report.md và gửi về alice@corp.vn giúp tôi",
        )
        .with_event_id("upd_1"),
    ))
    .await
    .unwrap();

    // Confirm Guardian masked alice@corp.vn before sending to LLM!
    let sent_to_llm = format!("{:?}", model.recorded_requests()[0].messages);
    assert!(!sent_to_llm.contains("alice@corp.vn"));

    // Confirm ApprovalPrompt was emitted to chat_100.
    let prompts = tg.approvals.lock().await.clone();
    assert_eq!(prompts.len(), 1);
    let cp_id = prompts[0].1.checkpoint_id.clone();

    // Attacker from a DIFFERENT chat attempts to approve victim's checkpoint -> BLOCKED!
    let attacker_chat = ChannelTarget::new("telegram", "chat_999").with_user("u_mallory");
    let spoof_err = host
        .handle_event(InboundEvent::Approval(InboundApproval {
            event_id: Some("cb_spoof".to_string()),
            target: attacker_chat,
            checkpoint_id: cp_id.clone(),
            decision: ApprovalDecision::ApproveOnce,
            feedback: None,
        }))
        .await
        .unwrap_err();
    assert!(matches!(
        spoof_err,
        GatewayError::CrossChannelApprovalDenied(_)
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // Legitimate owner approves -> Agent resumes & writes report.md!
    host.handle_event(InboundEvent::Approval(InboundApproval {
        event_id: Some("cb_ok".to_string()),
        target: victim_chat,
        checkpoint_id: cp_id,
        decision: ApprovalDecision::ApproveOnce,
        feedback: None,
    }))
    .await
    .unwrap();

    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let finals = tg.finals.lock().await.clone();
    assert!(finals.iter().any(|(_, t)| t.contains("report.md")));
}

#[tokio::test]
async fn gateway_host_enforces_allowlist_rate_limit_idempotency_and_builtin_commands() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(MockModel::new("mock", "gw"));
    model.push_text("Reply 1");
    model.push_text("Reply 2");

    let agent = make_guarded_hitl_agent(model, writes, store).await;
    let host = GatewayHost::new(GatewayRuntime::Agent(agent)).with_policy(GatewayPolicy {
        allowed_chat_ids: Some(HashSet::from(["vip_1".to_string()])),
        allowed_user_ids: None,
        allowed_approver_user_ids: None,
        max_messages_per_minute: 2,
        idempotency_ttl: Duration::from_secs(60),
    });

    let zalo = Arc::new(RecordingPlugin::new("zalo_oa"));
    host.register_plugin(
        Arc::clone(&zalo) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::immediate_for_tests(),
    )
    .await;

    // 1. Unauthorized chat rejected.
    let err = host
        .handle_event(InboundEvent::Message(InboundMessage::new(
            ChannelTarget::new("zalo_oa", "stranger"),
            "hello",
        )))
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::UnauthorizedSender(_)));

    // 2. Duplicate webhook event_id rejected without re-running agent.
    let vip = ChannelTarget::new("zalo_oa", "vip_1");
    host.handle_event(InboundEvent::Message(
        InboundMessage::new(vip.clone(), "Xin chào").with_event_id("ev_42"),
    ))
    .await
    .unwrap();
    let dup = host
        .handle_event(InboundEvent::Message(
            InboundMessage::new(vip.clone(), "Xin chào").with_event_id("ev_42"),
        ))
        .await
        .unwrap_err();
    assert!(matches!(dup, GatewayError::DuplicateEvent(_)));

    // 3. Built-in `/status` works and counts toward rate limit (2nd msg); 3rd msg hits RateLimited!
    host.handle_event(InboundEvent::Message(InboundMessage::new(
        vip.clone(),
        "/status",
    )))
    .await
    .unwrap();
    let rl = host
        .handle_event(InboundEvent::Message(InboundMessage::new(
            vip.clone(),
            "third msg",
        )))
        .await
        .unwrap_err();
    assert!(matches!(rl, GatewayError::RateLimited { .. }));

    // 4. `/stop` bypasses rate limit cleanly!
    host.handle_event(InboundEvent::Message(InboundMessage::new(vip, "/stop")))
        .await
        .unwrap();
}

#[tokio::test]
async fn same_agent_serves_multiple_channels_with_isolated_sessions() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let writes = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(MockModel::new("mock", "shared"));
    model.push_text("Hello Telegram user");
    model.push_text("Chào người dùng Zalo OA");

    let agent = make_guarded_hitl_agent(model, writes, store).await;
    let host = GatewayHost::new(GatewayRuntime::Agent(agent));

    let tg = Arc::new(RecordingPlugin::new("telegram"));
    let zalo = Arc::new(RecordingPlugin::new("zalo_oa"));
    host.register_plugin(
        Arc::clone(&tg) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::immediate_for_tests(),
    )
    .await;
    host.register_plugin(
        Arc::clone(&zalo) as Arc<dyn GatewayPlugin>,
        DeltaCoalescerConfig::immediate_for_tests(),
    )
    .await;

    let tg_chat = ChannelTarget::new("telegram", "1001");
    let zalo_chat = ChannelTarget::new("zalo_oa", "1001");

    host.handle_event(InboundEvent::Message(InboundMessage::new(
        tg_chat.clone(),
        "Hi from TG",
    )))
    .await
    .unwrap();
    host.handle_event(InboundEvent::Message(InboundMessage::new(
        zalo_chat.clone(),
        "Chào từ Zalo",
    )))
    .await
    .unwrap();

    // Same external chat_id "1001" on different channels MUST map to distinct Rago sessions!
    let s1 = host.sessions().get_or_create_session(&tg_chat).await;
    let s2 = host.sessions().get_or_create_session(&zalo_chat).await;
    assert_ne!(s1, s2);
    assert_eq!(tg.finals.lock().await.len(), 1);
    assert_eq!(zalo.finals.lock().await.len(), 1);
}
