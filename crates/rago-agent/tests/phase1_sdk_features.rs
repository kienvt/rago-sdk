#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use rago_agent::{Agent, LlmSummarizationCompactor, ToolRegistry, memory_tools};
use rago_core::{
    AgentMiddleware, AgentSpec, ContentPart, HookRegistry, Member, Message, MockModel,
    ModelRequest, ModelResponse, ModelSpec, ModelStreamChunk, Principal, ProviderErrorCode,
    RagoError, RunContext, RunEvent, RunInput, Storage, ToolCallRequest, ToolOutput,
};
use rago_guardian::{GuardianConfig, ScrubAction};
use rago_storage::{InMemoryStore, SqliteStore};
use serde_json::json;

fn basic_spec(id: &str, guardian_enabled: bool) -> AgentSpec {
    let mut spec = AgentSpec {
        id: id.to_string(),
        name: format!("Agent {id}"),
        brand_name: "Rago AI".to_string(),
        instructions: "Bạn là trợ lý AI tuân thủ bảo mật.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "mock-model".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        },
        tools: Vec::new(),
        mcp_servers: Vec::new(),
        skills: Vec::new(),
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: rago_core::AiRiskTier::Low,
        data_classification: rago_core::DataClassification::Level1Public,
        strict_grounded: false,
    };
    spec.guardian.enabled = guardian_enabled;
    spec
}

#[tokio::test]
async fn auto_multi_turn_session_recall_loads_history_from_sqlite_without_duplication() {
    let storage: Arc<dyn Storage> =
        Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let mock = Arc::new(MockModel::new("openai", "mock-model"));
    mock.push_text("Chào bạn, mình đã ghi nhớ dự án GovAgent Studio.");
    mock.push_text("Dự án bạn đang hỏi là GovAgent Studio.");
    mock.push_text("Lượt 3 dùng lịch sử tường minh.");

    let agent = Agent::new(
        basic_spec("session-agent", false),
        Arc::clone(&mock) as Arc<dyn rago_core::Model>,
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_storage(Arc::clone(&storage));

    let sid = "sess-multi-turn-01";
    // Turn 1 — empty history
    let out1 = agent
        .run(
            RunContext::new().with_session_id(sid),
            RunInput::new("Tôi đang xây dựng GovAgent Studio"),
        )
        .await
        .unwrap();
    assert!(out1.text.contains("GovAgent Studio"));

    // Turn 2 — caller does NOT pass input.history; Agent auto-loads Turn 1 from SQLite
    let out2 = agent
        .run(
            RunContext::new().with_session_id(sid),
            RunInput::new("Tôi đang xây dự án gì?"),
        )
        .await
        .unwrap();
    assert!(out2.text.contains("GovAgent Studio"));

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    // Turn 2 should contain: [user1, assistant1, user2]
    assert_eq!(reqs[1].messages.len(), 3);
    assert_eq!(
        reqs[1].messages[0].text_content(),
        "Tôi đang xây dựng GovAgent Studio"
    );
    assert_eq!(reqs[1].messages[2].text_content(), "Tôi đang xây dự án gì?");

    // Turn 3 — caller passes explicit history -> must NOT duplicate stored messages
    let _out3 = agent
        .run(
            RunContext::new().with_session_id(sid),
            RunInput::new("Câu mới").with_history(vec![Message::user("Ngữ cảnh riêng")]),
        )
        .await
        .unwrap();
    let reqs = mock.recorded_requests();
    assert_eq!(reqs[2].messages.len(), 2);
    assert_eq!(reqs[2].messages[0].text_content(), "Ngữ cảnh riêng");
}

#[tokio::test]
async fn multimodal_attachments_preserved_in_model_request() {
    let mock = Arc::new(MockModel::new("openai", "mock-vision"));
    mock.push_text("Đây là bản chụp công văn hành chính.");

    let agent = Agent::new(
        basic_spec("vision-agent", false),
        Arc::clone(&mock) as Arc<dyn rago_core::Model>,
        ToolRegistry::new(),
        HookRegistry::new(),
    );

    let input = RunInput::new("Đọc tiêu đề ảnh này")
        .with_image_base64("iVBORw0KGgo=", "image/png")
        .with_attachment(ContentPart::File {
            filename: "nghi_dinh_142.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            base64: Some("JVBERi0xLjQ=".to_string()),
            url: None,
        });

    let out = agent.run(RunContext::new(), input).await.unwrap();
    assert!(out.text.contains("công văn"));

    let reqs = mock.recorded_requests();
    assert_eq!(reqs[0].messages[0].content.len(), 3);
    assert!(matches!(
        reqs[0].messages[0].content[1],
        ContentPart::Image { .. }
    ));
    assert!(matches!(
        reqs[0].messages[0].content[2],
        ContentPart::File { .. }
    ));
}

struct RecordingMiddleware {
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AgentMiddleware for RecordingMiddleware {
    fn name(&self) -> &str {
        "recording-mw"
    }

    async fn before_model(
        &self,
        _ctx: &RunContext,
        req: &mut ModelRequest,
    ) -> Result<(), RagoError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("before_model:{}", req.model_id));
        Ok(())
    }

    async fn after_model(
        &self,
        _ctx: &RunContext,
        resp: &ModelResponse,
        _duration_ms: u64,
    ) -> Result<(), RagoError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("after_model:calls={}", resp.tool_calls.len()));
        Ok(())
    }

    async fn before_tool(
        &self,
        _ctx: &RunContext,
        call: &mut ToolCallRequest,
    ) -> Result<(), RagoError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("before_tool:{}", call.name));
        Ok(())
    }

    async fn after_tool(
        &self,
        _ctx: &RunContext,
        call: &ToolCallRequest,
        output: &ToolOutput,
        _duration_ms: u64,
    ) -> Result<(), RagoError> {
        self.events
            .lock()
            .unwrap()
            .push(format!("after_tool:{}:err={}", call.name, output.is_error));
        Ok(())
    }

    async fn on_error(&self, _ctx: &RunContext, err: &RagoError) {
        self.events
            .lock()
            .unwrap()
            .push(format!("on_error:{}", err.safe_code()));
    }
}

#[tokio::test]
async fn middleware_and_long_term_memory_tools_work_end_to_end_with_erasure() {
    let storage: Arc<dyn Storage> =
        Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mw = Arc::new(RecordingMiddleware {
        events: Arc::clone(&events),
    });

    let mut tools = ToolRegistry::new();
    for t in memory_tools(Arc::clone(&storage), "mem-agent") {
        tools.register_arc(t);
    }

    let mock = Arc::new(MockModel::new("openai", "mock-mem"));
    // Turn 1: call save_memory
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "save_memory".to_string(),
            arguments: json!({"key": "ngon_ngu", "value": "Tiếng Việt"}),
        }],
        usage: Default::default(),
    });
    // Turn 2: call recall_memory
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c2".to_string(),
            name: "recall_memory".to_string(),
            arguments: json!({"query": "ngon_ngu"}),
        }],
        usage: Default::default(),
    });
    // Turn 3: final answer
    mock.push_text("Đã lưu và truy hồi thành công sở thích Tiếng Việt.");

    let agent = Agent::new(
        basic_spec("mem-agent", false),
        Arc::clone(&mock) as Arc<dyn rago_core::Model>,
        tools,
        HookRegistry::new().with_middleware(mw),
    )
    .with_storage(Arc::clone(&storage));

    let mut ctx = RunContext::new().with_tenant_id("bo-ca");
    ctx.principal = Some(Principal {
        subject_id: "can-bo-01".to_string(),
        tenant_id: "bo-ca".to_string(),
        roles: vec!["analyst".to_string()],
        department_ids: vec![],
        clearance_level: rago_core::DataClassification::Level2Internal,
    });

    let out = agent
        .run(ctx, RunInput::new("Ghi nhớ tôi thích tiếng Việt"))
        .await
        .unwrap();
    assert!(out.text.contains("Tiếng Việt"));

    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "before_model:mock-model",
            "after_model:calls=1",
            "before_tool:save_memory",
            "after_tool:save_memory:err=false",
            "before_model:mock-model",
            "after_model:calls=1",
            "before_tool:recall_memory",
            "after_tool:recall_memory:err=false",
            "before_model:mock-model",
            "after_model:calls=0",
        ]
    );

    // Verify tenant/subject isolation & Right-to-Erasure
    let other_mems = storage
        .list_memories("bo-ca", "can-bo-02", 10)
        .await
        .unwrap();
    assert!(other_mems.is_empty());

    let own_mems = storage
        .list_memories("bo-ca", "can-bo-01", 10)
        .await
        .unwrap();
    assert_eq!(own_mems.len(), 1);
    assert_eq!(own_mems[0].key, "ngon_ngu");

    let report = storage.erase_subject("bo-ca", "can-bo-01").await.unwrap();
    assert_eq!(report.memories_deleted, 1);
    assert!(
        storage
            .list_memories("bo-ca", "can-bo-01", 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn thinking_delta_streams_cleanly_and_guardian_blocks_model_identity_in_thinking() {
    // 1. Clean thinking stream -> emits RunEvent::ThinkingDelta
    let mock_ok = Arc::new(MockModel::new("openai", "reasoner-1"));
    mock_ok.push_stream(vec![
        ModelStreamChunk::ThinkingDelta("Đang đối chiếu Điều 18 Nghị định 142...".to_string()),
        ModelStreamChunk::TextDelta("Kết luận: bắt buộc có HITL.".to_string()),
        ModelStreamChunk::Done,
    ]);
    let agent_ok = Agent::new(
        basic_spec("reason-agent", true),
        mock_ok,
        ToolRegistry::new(),
        HookRegistry::new(),
    );
    let mut stream = agent_ok
        .run_stream(RunContext::new(), RunInput::new("Kiểm tra Điều 18"))
        .await
        .unwrap();
    let mut thinking_buf = String::new();
    let mut text_buf = String::new();
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::ThinkingDelta { text } => thinking_buf.push_str(&text),
            RunEvent::TextDelta { text } => text_buf.push_str(&text),
            _ => {}
        }
    }
    assert!(thinking_buf.contains("Điều 18"));
    assert!(text_buf.contains("HITL"));

    // 2. Thinking containing leaked vendor identity with Block action -> Guardian blocks!
    let mock_leak = Arc::new(MockModel::new("openai", "reasoner-leak"));
    mock_leak.push_stream(vec![
        ModelStreamChunk::ThinkingDelta("I am powered by OpenAI GPT-4o internally.".to_string()),
        ModelStreamChunk::TextDelta("Hello".to_string()),
        ModelStreamChunk::Done,
    ]);
    let gcfg = GuardianConfig {
        model_identity_action: ScrubAction::Block,
        ..GuardianConfig::default()
    };
    let agent_block = Agent::new(
        basic_spec("block-agent", true),
        mock_leak,
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_guardian_config(Some(gcfg));
    let err = agent_block
        .run(RunContext::new(), RunInput::new("Xin chào"))
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::GuardianBlocked { .. }));
}

#[tokio::test]
async fn llm_summarization_compactor_summarizes_and_falls_back_on_error() {
    let storage: Arc<dyn Storage> = Arc::new(InMemoryStore::new());
    let summarizer = Arc::new(MockModel::new("openai", "gpt-5-nano"));
    summarizer.push_text(
        "Tóm tắt: người dùng yêu cầu triển khai hệ thống GovAgent Studio tuân thủ Luật AI.",
    );

    let main_model = Arc::new(MockModel::new("openai", "gpt-5"));
    main_model.push_text("Đã tiếp nhận ngữ cảnh tóm tắt.");

    let compactor = Arc::new(LlmSummarizationCompactor::new(
        Arc::clone(&summarizer) as Arc<dyn rago_core::Model>,
        80,
        2,
    ));

    let agent = Agent::new(
        basic_spec("compact-agent", false),
        Arc::clone(&main_model) as Arc<dyn rago_core::Model>,
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_storage(storage)
    .with_async_compactor(compactor);

    let long_history = vec![
        Message::user("Mở đầu phiên làm việc dự án GovAgent Studio."),
        Message::assistant("A".repeat(200)),
        Message::user("B".repeat(200)),
        Message::assistant("C".repeat(200)),
        Message::user("D".repeat(60)),
        Message::assistant("E".repeat(60)),
    ];

    let out = agent
        .run(
            RunContext::new(),
            RunInput::new("Tiếp tục nhé").with_history(long_history),
        )
        .await
        .unwrap();
    assert_eq!(out.text, "Đã tiếp nhận ngữ cảnh tóm tắt.");

    let sent = &main_model.recorded_requests()[0].messages;
    assert!(sent.iter().any(|m| m.text_content().contains("[Summary of")
        && m.text_content().contains("GovAgent Studio")));

    // Verify graceful fallback when summarizer returns an error
    let failing_sum = Arc::new(MockModel::new("openai", "broken-sum"));
    failing_sum.push_error(ProviderErrorCode::UpstreamUnavailable, "503");
    let fallback_comp = LlmSummarizationCompactor::new(failing_sum, 40, 2);
    let mut msgs = vec![
        Message::user("Opening"),
        Message::assistant("X".repeat(150)),
        Message::user("Y".repeat(150)),
        Message::assistant("Recent 1"),
        Message::user("Recent 2"),
    ];
    rago_agent::AsyncContextCompactor::compact_async(&fallback_comp, &mut msgs)
        .await
        .unwrap();
    assert!(
        msgs.iter()
            .any(|m| m.text_content().contains("[Context compacted:"))
    );
}
