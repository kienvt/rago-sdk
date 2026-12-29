use std::sync::Arc;

use async_trait::async_trait;
use rago::{
    Agent, AgentSpec, ApprovalDecision, ApprovalPrompt, AuditSink, ChannelTarget,
    DeltaCoalescerConfig, GatewayError, GatewayHost, GatewayPlugin, GatewayRuntime, HookRegistry,
    InboundApproval, InboundEvent, InboundMessage, InboundSink, MockModel, ModelResponse,
    NoOpAuditExporter, OutboundDelta, PolicyGate, RagoError, RunContext, RunOutput, SecurityGuard,
    SqliteStore, Storage, TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput, ToolRegistry, split_platform_message,
};
use serde_json::json;
use tokio::sync::Mutex;

struct DemoChannelPlugin {
    channel_id: String,
    max_chars: usize,
    last_checkpoint: Arc<Mutex<Option<String>>>,
}

impl DemoChannelPlugin {
    fn new(channel_id: &str, max_chars: usize) -> Self {
        Self {
            channel_id: channel_id.to_string(),
            max_chars,
            last_checkpoint: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl GatewayPlugin for DemoChannelPlugin {
    fn channel_id(&self) -> &str {
        &self.channel_id
    }

    async fn start(&self, _sink: InboundSink) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn send_delta(
        &self,
        target: &ChannelTarget,
        delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        println!(
            "  [{} -> chat:{}] delta #{}: {}",
            self.channel_id, target.chat_id, delta.sequence, delta.text
        );
        Ok(())
    }

    async fn send_approval_prompt(
        &self,
        target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        *self.last_checkpoint.lock().await = Some(prompt.checkpoint_id.clone());
        println!(
            "  [{} -> chat:{}] ⚠ HITL Prompt: tool={} ({:?}) cp={}",
            self.channel_id,
            target.chat_id,
            prompt.tool_name,
            prompt.capability,
            prompt.checkpoint_id
        );
        Ok(())
    }

    async fn send_final(
        &self,
        target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        let chunks = split_platform_message(&output.text, self.max_chars);
        for (i, chunk) in chunks.iter().enumerate() {
            println!(
                "  [{} -> chat:{}] final ({}/{}): {}",
                self.channel_id,
                target.chat_id,
                i + 1,
                chunks.len(),
                chunk
            );
        }
        Ok(())
    }
}

struct WriteNoteTool;

#[async_trait]
impl Tool for WriteNoteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_note".to_string(),
            description: "Write a workspace note".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "file": { "type": "string" } },
                "required": ["file"],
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
        Ok(ToolOutput::ok(format!("Saved note {}", args["file"])))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Rago SDK — M5 Multi-Channel GatewayHost Demo (100% Headless SDK) ===\n");

    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
    let mut reg = ToolRegistry::new();
    reg.register(WriteNoteTool);

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
"#,
    )?;
    let sec = SecurityGuard::new(
        policy,
        AuditSink::new(
            Some(Arc::clone(&store) as Arc<dyn Storage>),
            Arc::new(NoOpAuditExporter),
        ),
    );

    let model = Arc::new(MockModel::new("mock", "shared"));
    // Channel 1 (Telegram): requests write_note -> HITL pause -> ApproveOnce -> final
    model.push_response(ModelResponse {
        thinking: None,
        text: "Đang lưu ghi chú cho [EMAIL_1]...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "write_note".to_string(),
            arguments: json!({"file": "release_v5.md"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 20,
            completion_tokens: 15,
            total_tokens: 35,
        },
    });
    model.push_text("Đã lưu release_v5.md thành công!");
    // Channel 2 (Zalo OA): simple Q&A reply
    model.push_text("Chào bạn từ Zalo OA! Phiên của bạn hoàn toàn cô lập với Telegram.");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: multi_channel_agent
name: "Rago Omnichannel Agent"
instructions: "Hỗ trợ đa kênh an toàn."
model:
  provider: mock
  model_id: shared
guardian:
  enabled: true
  mask_pii: true
  canary: true
"#,
    )?;
    let agent = Arc::new(
        Agent::new(spec, model, reg, HookRegistry::default())
            .with_security(sec)
            .with_storage(store),
    );

    let host = GatewayHost::new(GatewayRuntime::Agent(agent));
    let tg = Arc::new(DemoChannelPlugin::new("telegram", 4096));
    let zalo = Arc::new(DemoChannelPlugin::new("zalo_oa", 2000));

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

    println!("[1] Telegram chat gửi yêu cầu có PII + thao tác ghi file (HITL):");
    let tg_target = ChannelTarget::new("telegram", "chat_501").with_user("minh");
    host.handle_event(InboundEvent::Message(InboundMessage::new(
        tg_target.clone(),
        "Lưu release_v5.md và gửi cho minh@rago.vn",
    )))
    .await?;

    if let Some(cp_id) = tg.last_checkpoint.lock().await.clone() {
        println!("[2] Người dùng Telegram bấm [Allow Once] cho checkpoint {cp_id}:");
        host.handle_event(InboundEvent::Approval(InboundApproval {
            event_id: None,
            target: tg_target.clone(),
            checkpoint_id: cp_id,
            decision: ApprovalDecision::ApproveOnce,
            feedback: None,
        }))
        .await?;
    }

    println!("\n[3] Zalo OA chat gọi cùng 1 AgentSpec với session cô lập:");
    let zalo_target = ChannelTarget::new("zalo_oa", "chat_501").with_user("lan");
    host.handle_event(InboundEvent::Message(InboundMessage::new(
        zalo_target.clone(),
        "Xin chào từ Zalo OA!",
    )))
    .await?;

    println!("\n[4] Kiểm tra built-in `/status` trên Telegram:");
    host.handle_event(InboundEvent::Message(InboundMessage::new(
        tg_target, "/status",
    )))
    .await?;

    Ok(())
}
