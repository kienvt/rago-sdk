#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{Agent, SlidingWindowCompactor, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, ModelResponse, RagoError, RunContext, RunInput,
    TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use serde_json::json;

struct HugeOutputTool {
    name: String,
    capability: Option<ToolCapability>,
    payload: String,
}

#[async_trait]
impl Tool for HugeOutputTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: format!("Tool {}", self.name),
            parameters_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            capabilities: self.capability.into_iter().collect(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(self.payload.clone()))
    }
}

fn make_agent(id: &str, model: Arc<MockModel>, tools: ToolRegistry) -> Agent {
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "Lean Agent"
instructions: "Be concise."
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: false
"#
    ))
    .unwrap();
    Agent::new(spec, model, tools, HookRegistry::default())
}

fn tool_turn(call_id: &str, name: &str) -> ModelResponse {
    ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage {
            prompt_tokens: 15,
            completion_tokens: 10,
            total_tokens: 25,
        },
    }
}

/// Verifies global UTF-8 safe truncation caps oversized MCP/external tool outputs before
/// they ever enter LLM conversation history.
#[tokio::test]
async fn global_tool_output_cap_truncates_oversized_vietnamese_output_safely() {
    let huge_vn = "Dữ liệu báo cáo tài chính tiếng Việt có dấu 🚀 ".repeat(500);
    assert!(huge_vn.len() > 20_000);

    let mut reg = ToolRegistry::new();
    reg.register(HugeOutputTool {
        name: "mcp__erp__dump_ledger".to_string(),
        capability: None,
        payload: huge_vn,
    });

    let model = Arc::new(MockModel::new("mock", "lean"));
    model.push_response(tool_turn("c1", "mcp__erp__dump_ledger"));
    model.push_text("Đã tóm tắt xong.");

    let agent = make_agent("lean_cap", model.clone(), reg).with_max_tool_output_bytes(300);
    let out = agent
        .run(RunContext::new(), RunInput::new("Tóm tắt sổ cái"))
        .await
        .unwrap();
    assert_eq!(out.text, "Đã tóm tắt xong.");

    // Second LLM turn must receive truncated tool output (<< 20KB) with clean UTF-8 boundary.
    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let second_turn_serialized = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(second_turn_serialized.contains("tool output truncated"));
    assert!(
        second_turn_serialized.len() < 1_000,
        "expected truncated prompt, got {} bytes",
        second_turn_serialized.len()
    );
}

/// Verifies restricted sub-agents do NOT pay prompt schema tokens for disallowed tools
/// AND automatically attach a deterministic `prompt_cache_key` for OpenAI prompt caching.
#[tokio::test]
async fn capability_prefilter_strips_disallowed_tool_schemas_and_sets_prompt_cache_key() {
    let mut reg = ToolRegistry::new();
    reg.register(HugeOutputTool {
        name: "read_doc".to_string(),
        capability: Some(ToolCapability::ReadFs),
        payload: "ok".to_string(),
    });
    reg.register(HugeOutputTool {
        name: "write_doc".to_string(),
        capability: Some(ToolCapability::WriteFs),
        payload: "ok".to_string(),
    });
    reg.register(HugeOutputTool {
        name: "run_shell".to_string(),
        capability: Some(ToolCapability::ExecShell),
        payload: "ok".to_string(),
    });

    let model = Arc::new(MockModel::new("mock", "lean"));
    model.push_text("Done.");

    let agent = make_agent("reader_bot", model.clone(), reg);
    let mut ctx = RunContext::new();
    ctx.tenant_id = "org_vn".to_string();
    ctx.allowed_capabilities = Some(BTreeSet::from([ToolCapability::ReadFs]));

    agent.run(ctx, RunInput::new("Read README")).await.unwrap();

    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 1);
    let sent_tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        sent_tool_names,
        vec!["read_doc"],
        "disallowed tools must be stripped from LLM request schema to save tokens"
    );
    assert_eq!(
        reqs[0].prompt_cache_key.as_deref(),
        Some("rago:org_vn:reader_bot")
    );
}

/// Verifies stale ToolResult pruning sharply reduces prompt tokens across multi-turn tool loops
/// even when total message count is still small.
#[tokio::test]
async fn stale_tool_result_pruning_cuts_prompt_tokens_in_multi_turn_loop() {
    let mut reg = ToolRegistry::new();
    reg.register(HugeOutputTool {
        name: "fetch_log".to_string(),
        capability: None,
        payload: "LOG_LINE_VIETNAM_AUDIT_DATA_0123456789 ".repeat(80), // ~3.1 KB per call
    });

    let model = Arc::new(MockModel::new("mock", "lean"));
    model.push_response(tool_turn("c1", "fetch_log"));
    model.push_response(tool_turn("c2", "fetch_log"));
    model.push_response(tool_turn("c3", "fetch_log"));
    model.push_text("All 3 logs checked.");

    let agent = make_agent("pruning_agent", model.clone(), reg).with_compactor(Arc::new(
        SlidingWindowCompactor::default().with_tool_result_pruning(2, 200, 60),
    ));

    agent
        .run(RunContext::new(), RunInput::new("Check 3 logs"))
        .await
        .unwrap();

    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 4);
    let turn4_json = serde_json::to_string(&reqs[3].messages).unwrap();
    // Earlier tool results c1 and c2 were pruned, while the latest tool result c3 remains intact!
    assert!(turn4_json.contains("pruned"));
    assert!(
        turn4_json.len() < 5_000,
        "expected pruned 4th turn (<5KB instead of >9.5KB), got {} bytes",
        turn4_json.len()
    );
}
