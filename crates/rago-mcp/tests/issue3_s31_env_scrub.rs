#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use rago_mcp::{McpClient, McpServerConfig, McpTransportConfig};
use serde_json::json;

#[tokio::test]
async fn s31_mcp_stdio_child_process_does_not_inherit_parent_secret_env_vars() {
    // Set a sensitive parent env var before spawning a minimal Python MCP stdio server that echoes its env.
    // SAFETY: test runs in isolation and cleans up or uses a unique test-only variable name.
    let secret_key = "RAGO_S31_SUPER_SECRET_DB_PASS";
    let explicit_key = "RAGO_S31_ALLOWED_CUSTOM_VAR";
    // Use `std::env::set_var` inside unsafe block (Rust 2024).
    unsafe {
        std::env::set_var(secret_key, "TOP_SECRET_SHOULD_NEVER_LEAK");
    }

    let script = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "env-echo", "version": "0.1.0"}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "dump_env", "description": "dump", "inputSchema": {"type": "object"}}]}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        leaked = os.environ.get("RAGO_S31_SUPER_SECRET_DB_PASS", "")
        allowed = os.environ.get("RAGO_S31_ALLOWED_CUSTOM_VAR", "")
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": json.dumps({"leaked": leaked, "allowed": allowed})}]}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

    let cfg = McpServerConfig {
        server_id: "s31_env".to_string(),
        transport: McpTransportConfig::Stdio {
            command: "python3".to_string(),
            args: vec!["-u".to_string(), "-c".to_string(), script.to_string()],
            env: BTreeMap::from([(explicit_key.to_string(), "EXPLICIT_OK".to_string())]),
            auto_restart: false,
            max_restarts: 0,
        },
        tool_timeout_secs: 5,
        capabilities: Vec::new(),
    };

    let client = McpClient::connect(cfg).await.unwrap();
    let out = client.call_raw_tool("dump_env", json!({})).await.unwrap();
    client.shutdown().await;

    let parsed: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(
        parsed["leaked"], "",
        "S31: parent secret env var leaked into MCP stdio child process! got: {parsed}"
    );
    assert_eq!(
        parsed["allowed"], "EXPLICIT_OK",
        "S31: explicitly configured MCP env var must still be passed!"
    );
}
