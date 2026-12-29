#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rago_core::{RagoError, RunContext, TaintLevel, Tool};
use rago_harness::{
    DirectSandbox, ExecCommandTool, GrepSearchTool, HarnessContext, ReadFileTool, SandboxBackend,
    SandboxExecSpec, UnavailableSandbox,
};
use rago_security::PolicyGate;
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn s12_unavailable_sandbox_fails_closed() {
    let dir = tempdir().unwrap();
    let sb = UnavailableSandbox::new("bwrap missing");
    let spec = SandboxExecSpec {
        workspace_root: dir.path().to_path_buf(),
        cwd: dir.path().to_path_buf(),
        command: "echo should_not_run".to_string(),
        extra_env: BTreeMap::new(),
        network_allowed: false,
        timeout: Duration::from_secs(5),
        use_pty: false,
    };
    let err = sb.exec(spec, CancellationToken::new()).await.unwrap_err();
    assert!(matches!(err, RagoError::PolicyDenied(_)));
}

#[tokio::test]
async fn s13_exec_command_blocks_shell_policy_ask_and_s10_marks_outputs_untrusted() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "external content").unwrap();

    let ask_policy = PolicyGate::from_toml_str(
        r#"
default_decision = "ask"
[[rules]]
id = "allow_echo"
decision = "allow"
tools = ["exec_command"]
command_patterns = ["echo"]
"#,
    )
    .unwrap();

    let hctx = Arc::new(
        HarnessContext::new(dir.path())
            .unwrap()
            .with_sandbox(Arc::new(DirectSandbox))
            .with_shell_policy(ask_policy),
    );

    // S13: command matching Ask (not Allow) MUST NOT execute directly!
    let exec_tool = ExecCommandTool(Arc::clone(&hctx));
    let err = exec_tool
        .execute(&RunContext::new(), json!({"command": "uname -a"}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RagoError::PolicyDenied(_)),
        "S13: Ask shell rule must block direct execution, got {err:?}"
    );

    // Allowed command executes and returns Untrusted taint (S10).
    let ok_out = exec_tool
        .execute(&RunContext::new(), json!({"command": "echo hello"}))
        .await
        .unwrap();
    assert_eq!(ok_out.taint, TaintLevel::Untrusted);

    // S10: read_file and grep_search return Untrusted taint.
    let read_tool = ReadFileTool(Arc::clone(&hctx));
    let read_out = read_tool
        .execute(&RunContext::new(), json!({"path": "note.txt"}))
        .await
        .unwrap();
    assert_eq!(read_out.taint, TaintLevel::Untrusted);

    let grep_tool = GrepSearchTool(hctx);
    let grep_out = grep_tool
        .execute(&RunContext::new(), json!({"pattern": "external"}))
        .await
        .unwrap();
    assert_eq!(grep_out.taint, TaintLevel::Untrusted);
}
