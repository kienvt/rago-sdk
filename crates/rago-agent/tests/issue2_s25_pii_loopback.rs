#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, ModelResponse, RagoError, RunContext, RunInput,
    TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use serde_json::json;

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "lookup_order".to_string(),
            description: "Looks up order".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"id": {"type": "string"}}}),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(format!(
            "Order {} confirmed for contact 0987654321",
            args["id"].as_str().unwrap_or("unknown")
        )))
    }
}

#[tokio::test]
async fn s25_unmasked_pii_never_loops_back_to_model_on_second_turn_in_same_run() {
    let model = Arc::new(MockModel::new("mock", "s25"));
    model.push_response(ModelResponse {
        text: "Đang kiểm tra đơn hàng cho số [[RAGO_PII_PHONE_1]]".to_string(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "lookup_order".to_string(),
            arguments: json!({"id": "ORD-1"}),
        }],
        usage: TokenUsage::default(),
    });
    model.push_text("Đã hoàn tất kiểm tra cho [[RAGO_PII_PHONE_1]].");

    let mut tools = ToolRegistry::new();
    tools.register(EchoTool);

    let spec = AgentSpec::from_yaml_str(
        r#"
id: pii-agent
name: "PII Agent"
instructions: "Help the user."
model:
  provider: mock
  model_id: s25
guardian:
  enabled: true
  mask_pii: true
"#,
    )
    .unwrap();

    let agent = Agent::new(spec, model.clone(), tools, HookRegistry::new());
    let out = agent
        .run(
            RunContext::new(),
            RunInput::new("Số điện thoại của tôi là 0912345678, kiểm tra đơn ORD-1."),
        )
        .await
        .unwrap();

    // User output gets unmasked cleanly.
    assert!(out.text.contains("0912345678"));

    let requests = model.recorded_requests();
    assert_eq!(requests.len(), 2);

    // Request 1 must mask user's phone number.
    let req1_dump = format!("{:?}", requests[0].messages);
    assert!(
        !req1_dump.contains("0912345678"),
        "S25: request 1 leaked raw PII: {req1_dump}"
    );

    // Request 2 MUST NOT contain the unmasked user phone OR raw tool-returned phone!
    let req2_dump = format!("{:?}", requests[1].messages);
    assert!(
        !req2_dump.contains("0912345678"),
        "S25: request 2 leaked unmasked assistant PII back to model: {req2_dump}"
    );
    assert!(
        !req2_dump.contains("0987654321"),
        "S25: request 2 leaked raw tool output PII back to model: {req2_dump}"
    );
}
