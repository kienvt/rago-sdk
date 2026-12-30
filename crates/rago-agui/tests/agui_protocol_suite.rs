#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use futures::StreamExt;
use rago_agent::{AgentFactory, ToolRegistry};
use rago_agui::{
    AgUiAdapter, AgUiContext, AgUiEvent, AgUiEventTranslator, AgUiMessage, AgUiTool,
    FrontendToolProxy, JsonPatchOp, RunAgentInput, compute_json_patch, encode_sse_data,
    parse_sse_data,
};
use rago_core::{
    DataClassification, HookRegistry, MockModel, ModelResponse, RunContext, RunEvent, TokenUsage,
    Tool, ToolCallRequest, ToolCapability,
};
use rago_provider::ProviderRegistry;
use serde_json::{Value, json};

#[test]
fn agui_events_serialize_compliant_wire_format_and_compute_rfc6902_json_patch() {
    let evt = AgUiEvent::TextMessageContent {
        message_id: "msg_1".to_string(),
        delta: "Xin chào tiếng Việt!".to_string(),
        timestamp: Some(1_700_000_000),
    };
    let sse = encode_sse_data(&evt).unwrap();
    assert!(sse.starts_with("data: {"));
    assert!(sse.ends_with("\n\n"));
    let json_val: Value =
        serde_json::from_str(sse.trim().strip_prefix("data:").unwrap().trim()).unwrap();
    assert_eq!(json_val["type"], "TEXT_MESSAGE_CONTENT");
    assert_eq!(json_val["messageId"], "msg_1");
    assert_eq!(json_val["delta"], "Xin chào tiếng Việt!");
    let decoded = parse_sse_data(sse.trim()).unwrap();
    assert_eq!(decoded, evt);

    // RFC 6902 JSON Patch diff for Shared State Synchronization (`STATE_DELTA`)
    let old = json!({ "loading": false, "step": "idle", "obsolete": 1 });
    let new = json!({ "loading": true, "step": "searching", "citationsCount": 3 });
    let ops = compute_json_patch(&old, &new);
    assert!(ops.contains(&JsonPatchOp::Remove {
        path: "/obsolete".to_string()
    }));
    assert!(ops.contains(&JsonPatchOp::Replace {
        path: "/loading".to_string(),
        value: json!(true)
    }));
    assert!(ops.contains(&JsonPatchOp::Add {
        path: "/citationsCount".to_string(),
        value: json!(3)
    }));

    // Declarative HITL & Gov-VN Classification custom events
    let hitl = AgUiEvent::hitl_approval_interrupt(
        "cp_99",
        "write_file",
        ToolCapability::WriteFs,
        "Modify main.rs",
        Some("+fn ok() {}".to_string()),
    );
    let hitl_json = serde_json::to_value(&hitl).unwrap();
    assert_eq!(hitl_json["type"], "CUSTOM");
    assert_eq!(hitl_json["name"], "rago.hitl_approval");
    assert_eq!(hitl_json["value"]["checkpointId"], "cp_99");

    let cls = AgUiEvent::data_classification(DataClassification::Level3Confidential);
    assert_eq!(serde_json::to_value(&cls).unwrap()["value"]["level"], 3);
}

#[test]
fn translator_brackets_thinking_text_tool_calls_and_hitl_in_valid_order() {
    let mut tr = AgUiEventTranslator::new("thread_1", "run_1");
    let mut all = Vec::new();
    all.extend(tr.translate(RunEvent::ThinkingDelta {
        text: "Đang suy luận...".to_string(),
    }));
    all.extend(tr.translate(RunEvent::TextDelta {
        text: "Kết quả ".to_string(),
    }));
    all.extend(tr.translate(RunEvent::ToolCallRequested {
        call_id: "tc_1".to_string(),
        tool_name: "highlight_section".to_string(),
        args_redacted: json!({"section": "dieu-18"}),
    }));
    all.extend(tr.translate(RunEvent::ApprovalRequired {
        checkpoint_id: "cp_1".to_string(),
        tool_name: "write_file".to_string(),
        capability: ToolCapability::WriteFs,
        summary: "Ghi file".to_string(),
        diff_preview: None,
    }));
    all.extend(tr.translate(RunEvent::RunPaused {
        checkpoint_id: "cp_1".to_string(),
    }));

    let types: Vec<String> = all
        .iter()
        .map(|e| {
            serde_json::to_value(e).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();

    assert_eq!(types[0], "RUN_STARTED");
    assert!(types.contains(&"REASONING_START".to_string()));
    assert!(types.contains(&"REASONING_END".to_string()));
    assert!(types.contains(&"TEXT_MESSAGE_START".to_string()));
    assert!(types.contains(&"TEXT_MESSAGE_END".to_string()));
    assert!(types.contains(&"TOOL_CALL_START".to_string()));
    assert!(types.contains(&"TOOL_CALL_ARGS".to_string()));
    assert!(types.contains(&"TOOL_CALL_END".to_string()));
    assert!(types.contains(&"CUSTOM".to_string()));
    assert_eq!(types.last().unwrap(), "RUN_FINISHED");
}

#[tokio::test]
async fn open_agui_adapter_runs_any_member_directly_without_server_or_fixed_agent_id() {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: Some("Kiểm tra UI tool highlight_section".to_string()),
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "fe_call_1".to_string(),
            name: "highlight_section".to_string(),
            arguments: json!({"sectionId": "dieu-18"}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Đã đánh dấu Điều 18 trên màn hình tài liệu của bạn.");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let mut tools = ToolRegistry::new();
    tools.register(FrontendToolProxy::new(AgUiTool {
        name: "highlight_section".to_string(),
        description: "Highlight a section in the frontend document viewer".to_string(),
        parameters: json!({"type": "object", "properties": {"sectionId": {"type": "string"}}}),
    }));

    let yaml = r#"
id: open-member
name: Open Member
instructions: Hỗ trợ tương tác UI.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = Arc::new(
        AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new()).unwrap(),
    );

    // Mount directly via AgUiAdapter::for_member — NO rago-server, NO fixed agent_id!
    let adapter = AgUiAdapter::for_member(agent);
    let input = RunAgentInput {
        thread_id: "thr_desktop_1".to_string(),
        run_id: "run_desktop_1".to_string(),
        state: json!({ "activeDoc": "law-134" }),
        messages: vec![AgUiMessage::user("m1", "Hãy đánh dấu Điều 18 giúp tôi")],
        tools: vec![],
        context: vec![AgUiContext {
            description: "Active Document".to_string(),
            value: "Luật AI 134/2025/QH15".to_string(),
        }],
        forwarded_props: json!({}),
        resume: None,
    };

    let mut stream = adapter.run_stream(RunContext::new(), input).await.unwrap();
    let mut events = Vec::new();
    while let Some(evt) = stream.next().await {
        events.push(evt);
    }

    assert!(events.iter().any(
        |e| matches!(e, AgUiEvent::RunStarted { thread_id, .. } if thread_id == "thr_desktop_1")
    ));
    assert!(events.iter().any(|e| matches!(e, AgUiEvent::StateSnapshot { snapshot, .. } if snapshot["activeDoc"] == "law-134")));
    assert!(events.iter().any(|e| matches!(e, AgUiEvent::ToolCallStart { tool_call_name, .. } if tool_call_name == "highlight_section")));
    assert!(events.iter().any(
        |e| matches!(e, AgUiEvent::TextMessageContent { delta, .. } if delta.contains("Điều 18"))
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgUiEvent::RunFinished { .. }))
    );

    // Verify FrontendToolProxy definition & execution directly
    let proxy = FrontendToolProxy::new(AgUiTool {
        name: "open_tab".to_string(),
        description: "Open UI tab".to_string(),
        parameters: json!({"type": "object"}),
    });
    let out = proxy
        .execute(&RunContext::new(), json!({"tab": "audit"}))
        .await
        .unwrap();
    assert!(out.content.contains("delegated_to_frontend"));
}
