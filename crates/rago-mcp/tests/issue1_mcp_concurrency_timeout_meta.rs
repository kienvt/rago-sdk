#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::{Duration, Instant};

use rago_core::{DataClassification, Principal, RagoError, RunContext};
use rago_mcp::{McpClient, McpServerConfig};
use serde_json::json;
use tempfile::tempdir;

/// Multi-threaded JSON-RPC 2.0 MCP stdio server in Python supporting concurrent tool calls,
/// echoing per-call `_meta` fields (`rago_tenant_id`, `rago_subject_id`, `rago_session_id`, `rago_run_id`),
/// and a `hang_tool` to verify per-call timeouts.
const CONCURRENT_MCP_SERVER_PY: &str = r#"
import json, sys, threading, time

write_lock = threading.Lock()

def send(obj):
    with write_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def handle_call(req_id, params):
    name = params.get("name")
    args = params.get("arguments") or {}
    meta = params.get("_meta") or {}
    if name == "slow_meta_echo":
        delay_ms = int(args.get("delay_ms", 150))
        time.sleep(delay_ms / 1000.0)
        payload = {
            "label": args.get("label", ""),
            "tenant_id": meta.get("rago_tenant_id"),
            "subject_id": meta.get("rago_subject_id"),
            "session_id": meta.get("rago_session_id"),
            "run_id": meta.get("rago_run_id"),
        }
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": json.dumps(payload)}],
                "isError": False
            }
        })
    elif name == "hang_tool":
        time.sleep(5.0)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": "done"}], "isError": False}
        })

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    method = req.get("method")
    req_id = req.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "concurrent-mcp", "version": "1.0.0"}
            }
        })
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "slow_meta_echo",
                        "description": "Sleeps concurrently and echoes _meta",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string"},
                                "delay_ms": {"type": "integer"}
                            }
                        }
                    },
                    {
                        "name": "hang_tool",
                        "description": "Hangs to test timeout",
                        "inputSchema": {"type": "object", "properties": {}}
                    }
                ]
            }
        })
    elif method == "tools/call":
        t = threading.Thread(target=handle_call, args=(req_id, req.get("params", {})), daemon=True)
        t.start()
"#;

#[tokio::test]
async fn issue1_26_mcp_executes_concurrently_propagates_meta_context_and_enforces_timeout() {
    let dir = tempdir().unwrap();
    let script_path = dir.path().join("concurrent_mcp.py");
    std::fs::write(&script_path, CONCURRENT_MCP_SERVER_PY).unwrap();

    let cfg = McpServerConfig::stdio(
        "conc",
        "python3",
        vec!["-u".to_string(), script_path.display().to_string()],
    )
    .with_tool_timeout_secs(1);

    let client = McpClient::connect(cfg).await.unwrap();
    let tools = client.discover_tools().await.unwrap();
    let slow_tool = tools
        .iter()
        .find(|t| t.definition().name == "conc__slow_meta_echo")
        .unwrap();
    let hang_tool = tools
        .iter()
        .find(|t| t.definition().name == "conc__hang_tool")
        .unwrap();

    let mut ctx_a = RunContext::new()
        .with_tenant_id("tenant-alpha")
        .with_session_id("sess-alpha");
    ctx_a.principal = Some(Principal {
        subject_id: "user-1".to_string(),
        tenant_id: "tenant-alpha".to_string(),
        roles: vec![],
        department_ids: vec![],
        clearance_level: DataClassification::Level1Public,
    });
    let mut ctx_b = RunContext::new()
        .with_tenant_id("tenant-beta")
        .with_session_id("sess-beta");
    ctx_b.principal = Some(Principal {
        subject_id: "user-2".to_string(),
        tenant_id: "tenant-beta".to_string(),
        roles: vec![],
        department_ids: vec![],
        clearance_level: DataClassification::Level1Public,
    });

    // 1. Concurrent execution: 2 calls sleeping 220ms each MUST overlap and finish well under 400ms!
    let started = Instant::now();
    let (res_a, res_b) = tokio::join!(
        slow_tool.execute(&ctx_a, json!({"label": "A", "delay_ms": 220})),
        slow_tool.execute(&ctx_b, json!({"label": "B", "delay_ms": 220})),
    );
    let elapsed = started.elapsed();
    let out_a: serde_json::Value = serde_json::from_str(&res_a.unwrap().content).unwrap();
    let out_b: serde_json::Value = serde_json::from_str(&res_b.unwrap().content).unwrap();

    assert!(
        elapsed < Duration::from_millis(410),
        "MCP calls should run concurrently rather than serially, took {:?}",
        elapsed
    );

    // 2. Per-call `_meta` propagation
    assert_eq!(out_a["tenant_id"], "tenant-alpha");
    assert_eq!(out_a["subject_id"], "user-1");
    assert_eq!(out_a["session_id"], "sess-alpha");
    assert_eq!(out_a["run_id"], ctx_a.run_id);

    assert_eq!(out_b["tenant_id"], "tenant-beta");
    assert_eq!(out_b["subject_id"], "user-2");
    assert_eq!(out_b["session_id"], "sess-beta");

    // 3. Per-call timeout enforcement (hang_tool sleeps 5s, timeout is 1s)
    let timeout_start = Instant::now();
    let err = hang_tool.execute(&ctx_a, json!({})).await.unwrap_err();
    assert!(
        matches!(
            err,
            RagoError::ToolTimeout {
                timeout_secs: 1,
                ..
            }
        ),
        "expected ToolTimeout, got {err:?}"
    );
    assert!(timeout_start.elapsed() < Duration::from_secs(3));

    client.shutdown().await;
}
