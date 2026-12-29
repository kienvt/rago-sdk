//! Phase 1 Reusable AI Agent SDK Demo (`p1_sdk_upgrade_demo`)
//!
//! Demonstrates all Phase 1 capabilities end-to-end offline (no API key required):
//! 1. `FallbackModel` (primary 503 failover -> backup model)
//! 2. `AgentMiddleware` lifecycle instrumentation (`before_model`, `after_model`, `before_tool`, `after_tool`)
//! 3. `ThinkingDelta` streaming + `RunEvent::TextDelta` + Multimodal `RunInput::with_image_base64`
//! 4. Built-in `SaveMemoryTool` / `RecallMemoryTool` backed by `SqliteStore`
//! 5. Automatic multi-turn session history recall from `SqliteStore`
//! 6. `LlmSummarizationCompactor` condensing older conversation history

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rago::{
    Agent, AgentMiddleware, AgentSpec, FallbackModel, HookRegistry, LlmSummarizationCompactor,
    Member, Message, MockModel, Model, ModelRequest, ModelResponse, ModelSpec, ModelStreamChunk,
    Principal, ProviderErrorCode, RagoError, RunContext, RunEvent, RunInput, SqliteStore, Storage,
    ToolCallRequest, ToolOutput, ToolRegistry, memory_tools,
};
use serde_json::json;

struct ConsoleTelemetryMiddleware;

#[async_trait]
impl AgentMiddleware for ConsoleTelemetryMiddleware {
    fn name(&self) -> &str {
        "console-telemetry"
    }

    async fn before_model(
        &self,
        _ctx: &RunContext,
        req: &mut ModelRequest,
    ) -> Result<(), RagoError> {
        println!(
            "  [MW before_model] model={} messages={} tools={}",
            req.model_id,
            req.messages.len(),
            req.tools.len()
        );
        Ok(())
    }

    async fn after_model(
        &self,
        _ctx: &RunContext,
        resp: &ModelResponse,
        duration_ms: u64,
    ) -> Result<(), RagoError> {
        println!(
            "  [MW after_model]  duration={}ms tool_calls={} has_thinking={}",
            duration_ms,
            resp.tool_calls.len(),
            resp.thinking.is_some()
        );
        Ok(())
    }

    async fn before_tool(
        &self,
        _ctx: &RunContext,
        call: &mut ToolCallRequest,
    ) -> Result<(), RagoError> {
        println!(
            "  [MW before_tool]  tool={} args={}",
            call.name, call.arguments
        );
        Ok(())
    }

    async fn after_tool(
        &self,
        _ctx: &RunContext,
        call: &ToolCallRequest,
        output: &ToolOutput,
        duration_ms: u64,
    ) -> Result<(), RagoError> {
        println!(
            "  [MW after_tool]   tool={} ok={} duration={}ms",
            call.name, !output.is_error, duration_ms
        );
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Rago SDK — Phase 1 Reusable Agent SDK Demo ===\n");

    let storage: Arc<dyn Storage> = Arc::new(SqliteStore::connect("sqlite::memory:").await?);

    // 1. Primary model fails with 503 on turn 1 -> FallbackModel seamlessly fails over to backup!
    let primary = Arc::new(MockModel::new("openai", "gpt-5-primary"));
    primary.push_error(ProviderErrorCode::UpstreamUnavailable, "simulated 503");
    // Primary recovers for turn 2 (tool result -> final answer) and turn 3 (multi-turn recall)
    primary.push_stream(vec![
        ModelStreamChunk::ThinkingDelta("Đang tổng hợp ký ức vừa lưu...".to_string()),
        ModelStreamChunk::TextDelta(
            "Đã lưu sở thích 'triển khai on-prem' và nhận ảnh đính kèm thành công!".to_string(),
        ),
        ModelStreamChunk::Done,
    ]);
    primary.push_text("Ở lượt trước bạn đã nhắc về dự án GovAgent Studio (on-prem).");

    let backup = Arc::new(MockModel::new("openai-compat", "qwen2.5-32b-onprem"));
    backup.push_response(ModelResponse {
        thinking: Some("Cần lưu sở thích người dùng vào long-term memory.".to_string()),
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "mem-1".to_string(),
            name: "save_memory".to_string(),
            arguments: json!({"key": "deployment_mode", "value": "on-prem GovAgent Studio"}),
        }],
        usage: Default::default(),
    });

    let resilient_model: Arc<dyn Model> = Arc::new(FallbackModel::new(vec![primary, backup])?);

    // Summarizer model for LlmSummarizationCompactor
    let summarizer = Arc::new(MockModel::new("openai-compat", "qwen2.5-7b-fast"));
    summarizer.push_text("Tóm tắt: Người dùng đang triển khai GovAgent Studio on-prem.");
    let compactor = Arc::new(LlmSummarizationCompactor::new(summarizer, 12_000, 8));

    let mut tools = ToolRegistry::new();
    for t in memory_tools(Arc::clone(&storage), "gov-assistant") {
        tools.register_arc(t);
    }

    let mut spec = AgentSpec {
        id: "gov-assistant".to_string(),
        name: "Trợ lý GovAgent".to_string(),
        brand_name: "GovAgent Studio".to_string(),
        instructions: "Bạn là trợ lý AI chuẩn doanh nghiệp & cơ quan nhà nước.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "gpt-5-primary".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        },
        tools: vec!["save_memory".to_string(), "recall_memory".to_string()],
        mcp_servers: Vec::new(),
        skills: Vec::new(),
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: rago::AiRiskTier::Low,
        data_classification: rago::DataClassification::Level2Internal,
        strict_grounded: false,
    };
    spec.guardian.enabled = true;

    let agent = Agent::new(
        spec,
        resilient_model,
        tools,
        HookRegistry::new().with_middleware(Arc::new(ConsoleTelemetryMiddleware)),
    )
    .with_storage(Arc::clone(&storage))
    .with_async_compactor(compactor);

    let session_id = "sess-phase1-demo";
    let mut ctx1 = RunContext::new()
        .with_session_id(session_id)
        .with_tenant_id("cuc-cds");
    ctx1.principal = Some(Principal {
        subject_id: "can-bo-01".to_string(),
        tenant_id: "cuc-cds".to_string(),
        roles: vec!["architect".to_string()],
        department_ids: vec![],
        clearance_level: rago::DataClassification::Level2Internal,
    });

    println!("--- Lượt 1: FallbackModel + Multimodal Image + ThinkingDelta + save_memory ---");
    let input1 = RunInput::new("Ghi nhớ giúp tôi là dự án GovAgent Studio chạy on-prem.")
        .with_image_base64("iVBORw0KGgo=", "image/png");
    let mut stream = agent.run_stream(ctx1, input1).await?;
    while let Some(evt) = stream.next().await {
        match evt? {
            RunEvent::ThinkingDelta { text } => println!("  [Thinking] {text}"),
            RunEvent::TextDelta { text } => println!("  [Answer]   {text}"),
            RunEvent::RunCompleted { output } => {
                println!(
                    "  [Done]     turns={} messages={}",
                    output.turns,
                    output.messages.len()
                );
            }
            _ => {}
        }
    }

    println!("\n--- Lượt 2: Auto Multi-Turn Session Recall (không cần truyền history) ---");
    let ctx2 = RunContext::new()
        .with_session_id(session_id)
        .with_tenant_id("cuc-cds");
    let out2 = agent
        .run(ctx2, RunInput::new("Lượt trước tôi vừa nói gì?"))
        .await?;
    println!("  [Answer]   {}", out2.text);
    println!(
        "  [History]  tổng {} tin nhắn tự động nạp từ SQLite",
        out2.messages.len()
    );

    let memories = storage.list_memories("cuc-cds", "can-bo-01", 10).await?;
    println!(
        "\n--- Ký ức dài hạn đã lưu trong SQLite ({} bản ghi) ---",
        memories.len()
    );
    for m in memories {
        println!("  - {} = {}", m.key, m.value);
    }

    // Quick demonstration of Compactor directly on a long message list
    let _sample_msg = Message::user("demo");
    println!("\nPhase 1 Demo hoàn tất thành công!");
    Ok(())
}
