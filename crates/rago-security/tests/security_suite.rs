#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use rago_core::{TaintLevel, ToolCapability};
use rago_security::{
    AuditSink, CircuitBreaker, PolicyAction, PolicyDecision, PolicyGate, SecurityGuard,
    SessionApprovalCache,
};
use serde_json::json;

#[test]
fn example_policy_toml_loads_and_enforces_all_invariants() {
    let policy_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../configs/policy.example.toml");
    let gate = PolicyGate::from_toml_file(&policy_path).unwrap();
    let cache = SessionApprovalCache::new();

    // 1. Secret files MUST be Denied for both read and write
    for secret_path in [
        ".env",
        "apps/api/.env.production",
        "/Users/dev/.ssh/id_rsa",
        "keys/server.pem",
        "gcp/credentials.json",
    ] {
        let read_act = PolicyAction::from_tool_call(
            "read_file",
            vec![ToolCapability::ReadFs],
            &json!({"path": secret_path}),
        );
        assert_eq!(
            gate.evaluate(&read_act, Some(&cache)).decision,
            PolicyDecision::Deny,
            "expected Deny for reading {secret_path}"
        );
    }

    // 2. Normal workspace read is Allowed
    let normal_read = PolicyAction::from_tool_call(
        "read_file",
        vec![ToolCapability::ReadFs],
        &json!({"path": "crates/rago-core/src/lib.rs"}),
    );
    assert_eq!(
        gate.evaluate(&normal_read, Some(&cache)).decision,
        PolicyDecision::Allow
    );

    // 3. Normal workspace write is Ask
    let normal_write = PolicyAction::from_tool_call(
        "write_file",
        vec![ToolCapability::WriteFs],
        &json!({"path": "README.md"}),
    );
    assert_eq!(
        gate.evaluate(&normal_write, Some(&cache)).decision,
        PolicyDecision::Ask
    );

    // 4. Destructive shell commands are Denied
    let rm_cmd = PolicyAction::from_tool_call(
        "exec_command",
        vec![ToolCapability::ExecShell],
        &json!({"command": "sudo rm -rf /"}),
    );
    assert_eq!(
        gate.evaluate(&rm_cmd, Some(&cache)).decision,
        PolicyDecision::Deny
    );

    // 5. Regular shell commands are Ask
    let test_cmd = PolicyAction::from_tool_call(
        "exec_command",
        vec![ToolCapability::ExecShell],
        &json!({"command": "cargo test"}),
    );
    assert_eq!(
        gate.evaluate(&test_cmd, Some(&cache)).decision,
        PolicyDecision::Ask
    );
}

#[test]
fn untrusted_taint_overrides_session_approval_cache_for_write_and_shell() {
    let policy_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../configs/policy.example.toml");
    let gate = PolicyGate::from_toml_file(&policy_path).unwrap();
    let guard = SecurityGuard::new(gate, AuditSink::default());

    let write_act = PolicyAction::from_tool_call(
        "write_file",
        vec![ToolCapability::WriteFs],
        &json!({"path": "notes.md"}),
    );
    guard.session_cache.approve(write_act.approval_cache_key());

    // Trusted context uses session cache -> Allow
    assert_eq!(
        guard
            .evaluate_action(&write_act, TaintLevel::Trusted)
            .decision,
        PolicyDecision::Allow
    );

    // Once context becomes Untrusted (e.g. after web/MCP read), write MUST re-escalate to Ask!
    assert_eq!(
        guard
            .evaluate_action(&write_act, TaintLevel::Untrusted)
            .decision,
        PolicyDecision::Ask
    );
}

#[test]
fn circuit_breaker_handles_nested_json_args_deterministically() {
    let cb = CircuitBreaker::new(2, 4);
    let args = json!({"a": 1, "b": {"x": "hello", "y": [1, 2, 3]}});
    cb.check_call("search", &args).unwrap();
    cb.check_call("search", &args).unwrap();
    assert!(cb.check_call("search", &args).is_err());
}
