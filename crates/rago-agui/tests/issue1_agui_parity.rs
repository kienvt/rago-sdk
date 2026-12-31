#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rago_agent::{AgentFactory, ToolRegistry};
use rago_agui::{
    AgUiAdapter, AgUiEvent, AgUiEventTranslator, AgUiInputContent, AgUiMessage, AgUiMessageContent,
    AgUiRole, AgUiTool, AgUiToolCall, AgUiToolFunction, ReasoningEventMode, RunAgentInput,
    agui_input_to_rago_input,
};
use rago_core::{
    ContentPart, HookRegistry, MockModel, ModelResponse, Role, RunContext, RunEvent, TokenUsage,
    Tool, ToolCallRequest, ToolDefinition, ToolOutput,
};
use rago_provider::ProviderRegistry;
use serde_json::json;

struct LookupWeatherTool;

#[async_trait]
impl Tool for LookupWeatherTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "get_weather".to_string(),
            description: "Returns weather".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"city": {"type": "string"}}}),
            capabilities: vec![],
            default_taint: Default::default(),
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, rago_core::RagoError> {
        Ok(ToolOutput::ok(format!(
            "Hà Nội: 26°C, nắng nhẹ (args={args})"
        )))
    }
}

#[tokio::test]
async fn issue1_2_tool_call_result_carries_real_tool_output_and_supports_hide_toggle() {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_weather".to_string(),
            name: "get_weather".to_string(),
            arguments: json!({"city": "Hanoi"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Thời tiết Hà Nội hôm nay 26°C.");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let mut tools = ToolRegistry::new();
    tools.register(LookupWeatherTool);

    let yaml = r#"
id: weather-agent
name: Weather Agent
instructions: Trả lời thời tiết.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = Arc::new(
        AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new()).unwrap(),
    );
    let adapter = AgUiAdapter::for_member(agent);

    let input = RunAgentInput {
        thread_id: "t-weather".to_string(),
        run_id: "r-weather".to_string(),
        messages: vec![AgUiMessage::user("u1", "Thời tiết Hà Nội?")],
        ..Default::default()
    };

    let events: Vec<AgUiEvent> = adapter
        .run_stream(RunContext::new(), input)
        .await
        .unwrap()
        .collect()
        .await;

    let tool_result = events.iter().find_map(|e| match e {
        AgUiEvent::ToolCallResult { content, .. } => Some(content.clone()),
        _ => None,
    });
    let content = tool_result.expect("expected TOOL_CALL_RESULT event");
    assert!(
        content.contains("Hà Nội: 26°C, nắng nhẹ"),
        "TOOL_CALL_RESULT must contain real tool output, got: {content}"
    );
}

#[tokio::test]
async fn issue1_3_and_18_frontend_tools_pause_for_client_and_preserve_user_assistant_tool_order() {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    // Turn 1: model calls frontend-defined tool `confirm_delete`
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "fe_confirm_1".to_string(),
            name: "confirm_delete".to_string(),
            arguments: json!({"recordId": 42}),
        }],
        usage: TokenUsage::default(),
    });
    // Turn 2 (after frontend returns tool result): model responds with final answer
    mock.push_text("Đã xóa bản ghi 42 theo xác nhận của bạn.");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock.clone());

    let yaml = r#"
id: copilot-agent
name: Copilot Agent
instructions: Hỗ trợ người dùng.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    // Note: server ToolRegistry is EMPTY — `confirm_delete` comes strictly from client `input.tools`!
    let agent = Arc::new(
        AgentFactory::from_yaml_str(yaml, &providers, ToolRegistry::new(), HookRegistry::new())
            .unwrap(),
    );
    let adapter = AgUiAdapter::for_member(agent);

    // Turn 1: CopilotKit sends user message + frontend tool schema
    let turn1_input = RunAgentInput {
        thread_id: "thr-hitl".to_string(),
        run_id: "run-hitl-1".to_string(),
        messages: vec![AgUiMessage::user("m1", "Xóa bản ghi 42")],
        tools: vec![AgUiTool {
            name: "confirm_delete".to_string(),
            description: "Ask user on frontend to confirm deletion".to_string(),
            parameters: json!({"type": "object", "properties": {"recordId": {"type": "integer"}}}),
        }],
        ..Default::default()
    };

    let events1: Vec<AgUiEvent> = adapter
        .run_stream(RunContext::new(), turn1_input)
        .await
        .unwrap()
        .collect()
        .await;

    // Must emit TOOL_CALL_START/ARGS/END and pause at RUN_FINISHED without calling model a 2nd time!
    assert_eq!(
        mock.recorded_requests().len(),
        1,
        "agent MUST pause on frontend tool call instead of continuing the loop"
    );
    assert!(
        mock.recorded_requests()[0]
            .tools
            .iter()
            .any(|t| t.name == "confirm_delete")
    );
    assert!(events1.iter().any(|e| matches!(
        e,
        AgUiEvent::ToolCallStart { tool_call_name, .. } if tool_call_name == "confirm_delete"
    )));
    assert!(events1.iter().any(|e| matches!(
        e,
        AgUiEvent::RunFinished { result: Some(r), .. }
            if r["status"] == "awaiting_frontend_tools"
    )));
    // Must NOT emit a fake server-side ToolCallResult!
    assert!(
        !events1
            .iter()
            .any(|e| matches!(e, AgUiEvent::ToolCallResult { .. }))
    );

    // Turn 2: CopilotKit sends full ordered transcript `[user, assistant(tool_calls), tool(result)]`
    let turn2_input = RunAgentInput {
        thread_id: "thr-hitl".to_string(),
        run_id: "run-hitl-2".to_string(),
        messages: vec![
            AgUiMessage::user("m1", "Xóa bản ghi 42"),
            AgUiMessage {
                id: "m2".to_string(),
                role: AgUiRole::Assistant,
                content: None,
                name: None,
                tool_calls: Some(vec![AgUiToolCall {
                    id: "fe_confirm_1".to_string(),
                    kind: "function".to_string(),
                    function: AgUiToolFunction {
                        name: "confirm_delete".to_string(),
                        arguments: "{\"recordId\":42}".to_string(),
                    },
                }]),
                tool_call_id: None,
                activity_type: None,
            },
            AgUiMessage::tool("m3", "fe_confirm_1", "{\"approved\":true}"),
        ],
        tools: vec![AgUiTool {
            name: "confirm_delete".to_string(),
            description: "Ask user on frontend to confirm deletion".to_string(),
            parameters: json!({"type": "object", "properties": {"recordId": {"type": "integer"}}}),
        }],
        ..Default::default()
    };

    let events2: Vec<AgUiEvent> = adapter
        .run_stream(RunContext::new(), turn2_input)
        .await
        .unwrap()
        .collect()
        .await;

    assert!(events2.iter().any(|e| matches!(
        e,
        AgUiEvent::TextMessageContent { delta, .. } if delta.contains("Đã xóa bản ghi 42")
    )));

    // Verify #18: exact message role order User -> Assistant -> Tool preserved in ModelRequest!
    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let roles: Vec<Role> = reqs[1].messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![Role::User, Role::Assistant, Role::Tool],
        "AG-UI adapter MUST preserve User -> Assistant -> Tool order without moving User to the end"
    );
}

#[test]
fn issue1_19_and_20_reasoning_modes_and_multimodal_agui_content() {
    // #19: Default emits REASONING_*; Thinking mode emits THINKING_*; Both emits both
    let mut tr_reasoning = AgUiEventTranslator::new("t1", "r1");
    let mut evts = tr_reasoning.translate(RunEvent::ThinkingDelta {
        text: "Bước 1".to_string(),
    });
    evts.extend(tr_reasoning.translate(RunEvent::TextDelta {
        text: "Xong".to_string(),
    }));
    let types: Vec<String> = evts
        .iter()
        .map(|e| {
            serde_json::to_value(e).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert!(types.contains(&"REASONING_START".to_string()));
    assert!(types.contains(&"REASONING_MESSAGE_START".to_string()));
    assert!(types.contains(&"REASONING_MESSAGE_CONTENT".to_string()));
    assert!(types.contains(&"REASONING_MESSAGE_END".to_string()));
    assert!(types.contains(&"REASONING_END".to_string()));
    assert!(!types.contains(&"THINKING_START".to_string()));

    let mut tr_legacy =
        AgUiEventTranslator::new("t1", "r1").with_reasoning_mode(ReasoningEventMode::Thinking);
    let legacy_evts = tr_legacy.translate(RunEvent::ThinkingDelta {
        text: "Legacy".to_string(),
    });
    assert!(
        legacy_evts
            .iter()
            .any(|e| matches!(e, AgUiEvent::ThinkingStart { .. }))
    );

    // #20: Deserialize multimodal AG-UI payload with text + binary image + binary PDF
    let raw_payload = json!({
        "threadId": "thr-mm",
        "runId": "run-mm",
        "messages": [{
            "id": "m1",
            "role": "user",
            "content": [
                { "type": "text", "text": "Phân tích ảnh và tài liệu này" },
                { "type": "binary", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                { "type": "binary", "mimeType": "application/pdf", "url": "https://docs.local/a.pdf", "filename": "a.pdf" }
            ]
        }]
    });
    let parsed: RunAgentInput = serde_json::from_value(raw_payload).unwrap();
    assert!(matches!(
        parsed.messages[0].content,
        Some(AgUiMessageContent::Parts(ref p)) if p.len() == 3
    ));
    let rago_input = agui_input_to_rago_input(&parsed);
    assert_eq!(rago_input.message, "Phân tích ảnh và tài liệu này");
    assert_eq!(rago_input.attachments.len(), 2);
    assert!(matches!(
        &rago_input.attachments[0],
        ContentPart::Image { mime_type, base64: Some(b), .. } if mime_type == "image/png" && b == "iVBORw0KGgo="
    ));
    assert!(matches!(
        &rago_input.attachments[1],
        ContentPart::File { filename, mime_type, .. } if filename == "a.pdf" && mime_type == "application/pdf"
    ));

    // Also verify builder `AgUiMessage::user_parts`
    let msg = AgUiMessage::user_parts(
        "m2",
        vec![AgUiInputContent::Text {
            text: "Xin chào".to_string(),
        }],
    );
    assert_eq!(msg.content.unwrap().text_only(), "Xin chào");
}
