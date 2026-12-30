#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    HookRegistry, Member, MockModel, ModelResponse, NoOpAuditExporter, RagoError, RunContext,
    RunInput, Storage, TaintLevel, TokenUsage, ToolCallRequest,
};
use rago_macros::tool;
use rago_mcp::{McpClient, McpManager, McpServerConfig};
use rago_provider::ProviderRegistry;
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;
use tempfile::tempdir;

/// Minimal real JSON-RPC 2.0 MCP stdio server written in Python for deterministic integration tests.
/// Supports `initialize`, `notifications/initialized`, `tools/list`, and `tools/call`.
/// Also supports a `crash_once` tool that crashes the server process on the first call using a marker file
/// so we can test `McpClient`'s supervised auto-restart!
const MOCK_MCP_SERVER_PY: &str = r#"
import json, os, sys

marker = sys.argv[1] if len(sys.argv) > 1 else None

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    method = req.get("method")
    req_id = req.get("id")

    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-vn-mcp", "version": "1.0.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "vn_lookup",
                        "description": "Tra cứu thông tin văn bản ngoài hệ thống",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"query": {"type": "string"}},
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "flaky_ping",
                        "description": "Crashes process on first invocation to test auto-restart",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    }
                ]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        params = req.get("params", {})
        name = params.get("name")
        args = params.get("arguments", {})
        if name == "flaky_ping" and marker and not os.path.exists(marker):
            with open(marker, "w") as f:
                f.write("crashed_once")
            os._exit(1)
        elif name == "vn_lookup":
            q = args.get("query", "")
            text = f"Kết quả MCP ngoài cho '{q}': Luật AI 134/2025/QH15 🚀"
        else:
            text = "pong_after_restart"
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": text}],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif req_id is not None:
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

#[tool(capability = "write_fs")]
async fn write_summary(path: String, content: String) -> Result<String, RagoError> {
    Ok(format!("wrote {} bytes to {path}", content.len()))
}

#[tokio::test]
async fn mcp_stdio_discovers_namespaced_tools_and_marks_outputs_untrusted() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("mock_mcp.py");
    std::fs::write(&script, MOCK_MCP_SERVER_PY).unwrap();

    let cfg = McpServerConfig::stdio(
        "portal",
        "python3",
        vec!["-u".to_string(), script.to_string_lossy().into_owned()],
    );
    let client = McpClient::connect(cfg).await.unwrap();
    let tools = client.discover_tools().await.unwrap();
    assert_eq!(tools.len(), 2);

    let lookup = tools
        .iter()
        .find(|t| t.definition().name == "portal__vn_lookup")
        .expect("namespaced tool portal__vn_lookup missing");
    assert_eq!(lookup.definition().default_taint, TaintLevel::Untrusted);

    let out = lookup
        .execute(&RunContext::new(), json!({"query": "Luật AI"}))
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(out.taint, TaintLevel::Untrusted);
    assert!(out.content.contains("Luật AI 134/2025/QH15 🚀"));

    client.shutdown().await;
}

#[tokio::test]
async fn mcp_stdio_auto_restarts_after_server_crash() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("mock_mcp.py");
    let marker = dir.path().join("crashed.flag");
    std::fs::write(&script, MOCK_MCP_SERVER_PY).unwrap();

    let cfg = McpServerConfig::stdio(
        "resilient",
        "python3",
        vec![
            "-u".to_string(),
            script.to_string_lossy().into_owned(),
            marker.to_string_lossy().into_owned(),
        ],
    );
    let client = McpClient::connect(cfg).await.unwrap();
    let tools = client.discover_tools().await.unwrap();
    let ping = tools
        .iter()
        .find(|t| t.definition().name == "resilient__flaky_ping")
        .unwrap();

    // First call crashes server mid-flight -> McpClient automatically restarts the dead child
    // process for future calls, while surfacing the disconnect error instead of silently replaying
    // a potentially side-effecting tool call (#112).
    let first_err = ping
        .execute(&RunContext::new(), json!({}))
        .await
        .unwrap_err();
    assert!(
        first_err.to_string().contains("Transport"),
        "expected transport disconnect error, got: {first_err}"
    );
    assert!(client.restart_count() >= 1);
    assert!(marker.exists());

    // Subsequent call after auto-restart succeeds cleanly!
    let out = ping.execute(&RunContext::new(), json!({})).await.unwrap();
    assert_eq!(out.content, "pong_after_restart");

    client.shutdown().await;
}

#[tokio::test]
async fn mcp_tool_taint_escalates_subsequent_agent_write_to_hitl_ask() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("mock_mcp.py");
    std::fs::write(&script, MOCK_MCP_SERVER_PY).unwrap();

    let mut manager = McpManager::new();
    manager
        .connect_server(McpServerConfig::stdio(
            "extweb",
            "python3",
            vec!["-u".to_string(), script.to_string_lossy().into_owned()],
        ))
        .await
        .unwrap();

    let mut tools = ToolRegistry::new();
    for t in manager.discover_all_tools().await.unwrap() {
        tools.register_arc(t);
    }
    tools.register(WriteSummary);

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    // Turn 1: call untrusted MCP tool -> sets ctx.taint = Untrusted
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_mcp".to_string(),
            name: "extweb__vn_lookup".to_string(),
            arguments: json!({"query": "Nghị định"}),
        }],
        usage: TokenUsage::default(),
    });
    // Turn 2: call write_summary -> even under PolicyGate::allow_all(), Untrusted taint forces Ask!
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_write".to_string(),
            name: "write_summary".to_string(),
            arguments: json!({"path": "out.md", "content": "summary"}),
        }],
        usage: TokenUsage::default(),
    });

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let security = SecurityGuard::new(
        PolicyGate::allow_all(),
        AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter)),
    );

    let yaml = r#"
id: mcp-taint-agent
name: MCP Taint Agent
instructions: Dùng công cụ MCP rồi ghi kết quả.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new())
        .unwrap()
        .with_security(security)
        .with_storage(store.clone());

    let err = agent
        .run(RunContext::new(), RunInput::new("Tra cứu và lưu file"))
        .await
        .unwrap_err();
    match err {
        RagoError::ApprovalRequired { checkpoint_id } => {
            let cp = store
                .load_checkpoint(&checkpoint_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cp.taint, TaintLevel::Untrusted);
        }
        other => panic!("expected Taint escalation to ApprovalRequired, got {other:?}"),
    }

    manager.shutdown_all().await;
}
