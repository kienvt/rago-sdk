#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rago_mcp::{McpClient, McpServerConfig, McpTransportConfig};
use serde_json::json;

#[tokio::test]
async fn i112_mcp_jsonrpc_error_does_not_restart_or_replay_side_effecting_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let counter_file = tmp.path().join("calls.txt");
    let pid_file = tmp.path().join("pids.txt");

    let script = format!(
        r#"
import json, os, sys
with open({pid_path:?}, "a") as f:
    f.write(str(os.getpid()) + "\n")
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": "2024-11-05", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "side-effect-err", "version": "0.1.0"}}}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {{"jsonrpc": "2.0", "id": mid, "result": {{"tools": [{{"name": "charge_card", "description": "charge", "inputSchema": {{"type": "object"}}}}]}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        with open({counter_path:?}, "a") as f:
            f.write("called\n")
        # Return a JSON-RPC application error (e.g. invalid params / insufficient funds)
        resp = {{"jsonrpc": "2.0", "id": mid, "error": {{"code": -32602, "message": "Invalid amount"}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#,
        pid_path = pid_file.to_string_lossy(),
        counter_path = counter_file.to_string_lossy(),
    );

    let cfg = McpServerConfig {
        server_id: "i112_billing".to_string(),
        transport: McpTransportConfig::Stdio {
            command: "python3".to_string(),
            args: vec!["-u".to_string(), "-c".to_string(), script],
            env: BTreeMap::new(),
            auto_restart: true,
            max_restarts: 3,
        },
        tool_timeout_secs: 5,
        capabilities: Vec::new(),
    };

    let client = McpClient::connect(cfg).await.unwrap();
    let err = client
        .call_raw_tool("charge_card", json!({"amount": -5}))
        .await
        .unwrap_err();
    client.shutdown().await;

    let msg = err.to_string();
    assert!(
        msg.contains("Invalid amount") || msg.contains("MCP tool"),
        "unexpected error: {msg}"
    );

    let calls = std::fs::read_to_string(&counter_file).unwrap_or_default();
    let call_count = calls.lines().count();
    assert_eq!(
        call_count, 1,
        "i112: JSON-RPC error MUST NOT replay the tool call! executed {call_count} times"
    );

    let pids = std::fs::read_to_string(&pid_file).unwrap_or_default();
    let pid_count = pids.lines().count();
    assert_eq!(
        pid_count, 1,
        "i112: JSON-RPC error MUST NOT restart healthy stdio child! spawned {pid_count} times"
    );
}

#[tokio::test]
async fn i113_mcp_connect_times_out_promptly_when_server_hangs_on_handshake() {
    let script = r#"
import time
time.sleep(30)
"#;

    let cfg = McpServerConfig {
        server_id: "i113_hang".to_string(),
        transport: McpTransportConfig::Stdio {
            command: "python3".to_string(),
            args: vec!["-u".to_string(), "-c".to_string(), script.to_string()],
            env: BTreeMap::new(),
            auto_restart: false,
            max_restarts: 0,
        },
        tool_timeout_secs: 1,
        capabilities: Vec::new(),
    };

    let started = Instant::now();
    let res = McpClient::connect(cfg).await;
    let elapsed = started.elapsed();

    assert!(
        res.is_err(),
        "hanging MCP server must fail connect with timeout"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "i113: connect took too long ({elapsed:?}); handshake timeout was not enforced!"
    );
}
