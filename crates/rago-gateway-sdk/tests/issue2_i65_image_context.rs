#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{AgentSpec, HookRegistry, MockModel, RunOutput};
use rago_gateway_sdk::{
    ApprovalPrompt, ChannelTarget, DeltaCoalescerConfig, GatewayError, GatewayHost, GatewayPlugin,
    GatewayRuntime, InboundAttachment, InboundEvent, InboundMessage, InboundSink, OutboundDelta,
};
use rago_storage::SqliteStore;
use tokio::sync::Mutex;

struct RecordingPlugin {
    channel: String,
    finals: Mutex<Vec<String>>,
}

impl RecordingPlugin {
    fn new(channel: &str) -> Self {
        Self {
            channel: channel.to_string(),
            finals: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl GatewayPlugin for RecordingPlugin {
    fn channel_id(&self) -> &str {
        &self.channel
    }
    async fn start(&self, _sink: InboundSink) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn send_delta(
        &self,
        _target: &ChannelTarget,
        _delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn send_final(
        &self,
        _target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        self.finals.lock().await.push(output.text.clone());
        Ok(())
    }
    async fn send_approval_prompt(
        &self,
        _target: &ChannelTarget,
        _prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
}

#[tokio::test]
async fn i65_gateway_image_attachment_preserves_session_history_and_persists_turn() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_text("Chào bạn, tôi nhớ mã dự án là RAGO-2026.");
    model.push_text("Tôi thấy ảnh của dự án RAGO-2026 rồi!");
    model.push_text("Vẫn nhớ cả lượt ảnh trước đó.");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: gw-img
name: "GW Image"
instructions: "Remember context."
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#,
    )
    .unwrap();
    let agent = Arc::new(
        Agent::new(
            spec,
            model.clone(),
            ToolRegistry::new(),
            HookRegistry::new(),
        )
        .with_storage(storage),
    );

    let host = GatewayHost::new(GatewayRuntime::Agent(agent));
    let tg = Arc::new(RecordingPlugin::new("telegram"));
    host.register_plugin(tg.clone(), DeltaCoalescerConfig::default())
        .await;

    let target = ChannelTarget::new("telegram", "chat-65");

    // Turn 1: text only
    host.handle_event(InboundEvent::Message(
        InboundMessage::new(target.clone(), "Mã dự án là RAGO-2026").with_event_id("e1"),
    ))
    .await
    .unwrap();

    // Turn 2: message WITH image attachment -> MUST load Turn 1 history AND persist Turn 2!
    let mut img_msg = InboundMessage::new(target.clone(), "Xem ảnh sơ đồ này").with_event_id("e2");
    img_msg.attachments.push(
        InboundAttachment::new("arch.png", "image/png", 128).with_data_base64("iVBORw0KGgo="),
    );
    host.handle_event(InboundEvent::Message(img_msg))
        .await
        .unwrap();

    // Turn 3: follow-up text -> MUST see BOTH Turn 1 AND Turn 2 (proving Turn 2 was persisted!)
    host.handle_event(InboundEvent::Message(
        InboundMessage::new(target, "Nhắc lại tên ảnh lúc nãy").with_event_id("e3"),
    ))
    .await
    .unwrap();

    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 3);

    // Request 2 (image turn) MUST include Turn 1 context + the image attachment!
    let req2_dump = format!("{:?}", reqs[1].messages);
    assert!(
        req2_dump.contains("RAGO-2026"),
        "i65: image turn lost previous session history! req2={req2_dump}"
    );
    assert!(
        req2_dump.contains("iVBORw0KGgo="),
        "i65: image payload missing in req2={req2_dump}"
    );

    // Request 3 MUST include Turn 1 AND Turn 2's messages (proving Turn 2 was persisted!)
    let req3_dump = format!("{:?}", reqs[2].messages);
    assert!(
        req3_dump.contains("RAGO-2026") && req3_dump.contains("Xem ảnh sơ đồ này"),
        "i65: image turn was NOT persisted to session storage! req3={req3_dump}"
    );
    assert_eq!(reqs[2].messages.len(), 5); // 2 prior user + 2 prior assistant + current user
}
