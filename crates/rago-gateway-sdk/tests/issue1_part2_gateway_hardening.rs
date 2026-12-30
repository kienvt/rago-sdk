#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, MockModel, ModelResponse, RagoError, RunContext, RunOutput,
    TaintLevel, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_gateway_sdk::{
    ApprovalDecision, ApprovalPrompt, ChannelTarget, DeltaCoalescerConfig, GatewayError,
    GatewayHost, GatewayPlugin, GatewayRuntime, InboundApproval, InboundAttachment, InboundEvent,
    InboundMessage, InboundSink, OutboundDelta, StorageBackedGatewayStateStore,
};
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;
use tokio::sync::Mutex;

struct MockPlugin {
    channel_id: String,
    fail_deltas: AtomicBool,
    fail_first_final: AtomicBool,
    finals: Arc<Mutex<Vec<String>>>,
    approvals_sent: Arc<Mutex<Vec<String>>>,
    delta_attempts: Arc<AtomicUsize>,
}

impl MockPlugin {
    fn new(channel_id: &str) -> Self {
        Self {
            channel_id: channel_id.to_string(),
            fail_deltas: AtomicBool::new(false),
            fail_first_final: AtomicBool::new(false),
            finals: Arc::new(Mutex::new(Vec::new())),
            approvals_sent: Arc::new(Mutex::new(Vec::new())),
            delta_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl GatewayPlugin for MockPlugin {
    fn channel_id(&self) -> &str {
        &self.channel_id
    }
    async fn start(&self, _sink: InboundSink) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn send_delta(
        &self,
        _target: &ChannelTarget,
        _delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        self.delta_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_deltas.load(Ordering::SeqCst) {
            return Err(GatewayError::Transport(
                "transient 429 rate limit".to_string(),
            ));
        }
        Ok(())
    }
    async fn send_approval_prompt(
        &self,
        _target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        self.approvals_sent
            .lock()
            .await
            .push(prompt.checkpoint_id.clone());
        Ok(())
    }
    async fn send_final(
        &self,
        _target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        if self.fail_first_final.swap(false, Ordering::SeqCst) {
            return Err(GatewayError::Transport(
                "transient network glitch".to_string(),
            ));
        }
        self.finals.lock().await.push(output.text.clone());
        Ok(())
    }
}

struct WriteTool(Arc<AtomicUsize>);

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".to_string(),
            description: "write".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }
    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("WROTE"))
    }
}

fn make_agent(model: Arc<MockModel>, tools: ToolRegistry) -> Agent {
    let spec = AgentSpec::from_yaml_str(
        r#"
id: gw-agent
name: "Gateway Agent"
instructions: "Help"
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: false
"#,
    )
    .unwrap();
    Agent::new(spec, model, tools, HookRegistry::default())
}

#[tokio::test]
async fn s17_and_issue50_persistent_state_blocks_group_hijack_and_concurrent_double_approve() {
    let sqlite = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let state_store = Arc::new(StorageBackedGatewayStateStore::new(sqlite.clone()));

    let hits = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "write_file".to_string(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    model.push_text("Approved and written!");

    let mut tools = ToolRegistry::new();
    tools.register(WriteTool(Arc::clone(&hits)));
    let agent = Arc::new(
        make_agent(model.clone(), tools)
            .with_security(SecurityGuard::new(
                PolicyGate::ask_all(),
                AuditSink::default(),
            ))
            .with_storage(sqlite.clone()),
    );

    // Instance 1 handles the user message and pauses for HITL approval.
    let plugin1 = Arc::new(MockPlugin::new("telegram"));
    let host1 = GatewayHost::new(GatewayRuntime::Agent(Arc::clone(&agent)))
        .with_state_store(state_store.clone());
    host1
        .register_plugin(plugin1.clone(), DeltaCoalescerConfig::default())
        .await;

    let alice_target = ChannelTarget::new("telegram", "group-100").with_user("alice");
    host1
        .handle_event(InboundEvent::Message(InboundMessage::new(
            alice_target.clone(),
            "write it",
        )))
        .await
        .unwrap();

    let sid_before_restart = host1.sessions().get_or_create_session(&alice_target).await;
    let cp_id = plugin1.approvals_sent.lock().await[0].clone();

    // Simulate a FULL RESTART / 2nd GatewayHost instance sharing the same SQLite state store (#50)!
    let plugin2 = Arc::new(MockPlugin::new("telegram"));
    let host2 = GatewayHost::new(GatewayRuntime::Agent(agent)).with_state_store(state_store);
    host2
        .register_plugin(plugin2.clone(), DeltaCoalescerConfig::default())
        .await;

    // #50: Session ID survives restart!
    let sid_after_restart = host2.sessions().get_or_create_session(&alice_target).await;
    assert_eq!(sid_before_restart, sid_after_restart);

    // S17: Bob in the SAME group chat CANNOT approve Alice's tool call!
    let bob_target = ChannelTarget::new("telegram", "group-100").with_user("bob");
    let hijack = host2
        .handle_event(InboundEvent::Approval(InboundApproval {
            event_id: None,
            target: bob_target,
            checkpoint_id: cp_id.clone(),
            decision: ApprovalDecision::ApproveOnce,
            feedback: None,
        }))
        .await
        .unwrap_err();
    assert!(matches!(hijack, GatewayError::UnauthorizedSender(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // S17: Alice fires TWO concurrent approval clicks — EXACTLY ONE succeeds!
    let f1 = host2.handle_event(InboundEvent::Approval(InboundApproval {
        event_id: None,
        target: alice_target.clone(),
        checkpoint_id: cp_id.clone(),
        decision: ApprovalDecision::ApproveOnce,
        feedback: None,
    }));
    let f2 = host2.handle_event(InboundEvent::Approval(InboundApproval {
        event_id: None,
        target: alice_target,
        checkpoint_id: cp_id,
        decision: ApprovalDecision::ApproveOnce,
        feedback: None,
    }));
    let (r1, r2) = tokio::join!(f1, f2);
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    assert_eq!(
        ok_count, 1,
        "S17: concurrent double-approval must succeed exactly once!"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(plugin2.finals.lock().await.len(), 1);
}

#[tokio::test]
async fn issue51_52_53_attachments_per_channel_retry_idempotency_and_delta_resilience() {
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_text("Processed attachment and survived delta error!");
    model.push_text("Second channel same event_id ok!");
    model.push_text("Retry after error succeeded!");

    let agent = Arc::new(make_agent(model.clone(), ToolRegistry::new()));
    let host = GatewayHost::new(GatewayRuntime::Agent(agent));

    let tg = Arc::new(MockPlugin::new("telegram"));
    tg.fail_deltas.store(true, Ordering::SeqCst);
    tg.fail_first_final.store(true, Ordering::SeqCst);
    let zalo = Arc::new(MockPlugin::new("zalo"));

    host.register_plugin(
        tg.clone(),
        DeltaCoalescerConfig {
            min_interval: std::time::Duration::ZERO,
            max_buffered_bytes: 1,
        },
    )
    .await;
    host.register_plugin(zalo.clone(), DeltaCoalescerConfig::default())
        .await;

    // #51 + #53: Attachment content reaches model AND failed intermediate send_delta + transient
    // send_final error still delivers the final response!
    let mut msg = InboundMessage::new(ChannelTarget::new("telegram", "c1"), "Analyze file")
        .with_event_id("evt-shared-1");
    msg.attachments.push(
        InboundAttachment::new("report.txt", "text/plain", 42)
            .with_text_content("SECRET_ATTACHMENT_BODY_99"),
    );
    msg.attachments.push(
        InboundAttachment::new("chart.png", "image/png", 128).with_data_base64("iVBORw0KGgo="),
    );
    host.handle_event(InboundEvent::Message(msg)).await.unwrap();

    assert_eq!(
        tg.finals.lock().await.as_slice(),
        &["Processed attachment and survived delta error!"],
        "#53: final response MUST be delivered even if send_delta fails!"
    );
    let sent_dump = format!("{:?}", model.recorded_requests()[0].messages);
    assert!(
        sent_dump.contains("SECRET_ATTACHMENT_BODY_99"),
        "#51: text attachment body must reach model!"
    );
    assert!(
        sent_dump.contains("iVBORw0KGgo=") && sent_dump.contains("image/png"),
        "#51: image attachment must reach model as ContentPart::Image! got: {sent_dump}"
    );

    // #52a: Different channel ("zalo") with the SAME event_id ("evt-shared-1") MUST NOT be dropped!
    let zalo_msg = InboundMessage::new(ChannelTarget::new("zalo", "c1"), "Hello Zalo")
        .with_event_id("evt-shared-1");
    host.handle_event(InboundEvent::Message(zalo_msg))
        .await
        .unwrap();
    assert_eq!(zalo.finals.lock().await.len(), 1);

    // #52b: Failed event (unknown channel) releases idempotency key so retry after channel
    // registration succeeds instead of being falsely rejected as DuplicateEvent!
    let retry_msg = InboundMessage::new(ChannelTarget::new("teams", "c1"), "Retry me")
        .with_event_id("evt-retry-1");
    assert!(
        host.handle_event(InboundEvent::Message(retry_msg.clone()))
            .await
            .is_err()
    );

    let teams = Arc::new(MockPlugin::new("teams"));
    host.register_plugin(teams.clone(), DeltaCoalescerConfig::default())
        .await;
    host.handle_event(InboundEvent::Message(retry_msg))
        .await
        .unwrap();
    assert_eq!(teams.finals.lock().await.len(), 1);
}
