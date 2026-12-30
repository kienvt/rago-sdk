#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rago_core::ToolCapability;
use rago_security::{PolicyAction, PolicyDecision, PolicyGate};

fn allow_public_and_git_status_gate() -> PolicyGate {
    PolicyGate::from_toml_str(
        r#"
default_decision = "deny"

[[rules]]
id = "allow-public"
decision = "allow"
tools = ["read_file", "copy_file"]
capabilities = ["read_fs"]
path_globs = ["public/**"]

[[rules]]
id = "allow-git-status"
decision = "allow"
tools = ["exec_command"]
capabilities = ["exec_shell"]
command_patterns = ["git status"]
"#,
    )
    .unwrap()
}

#[test]
fn s22a_allow_path_rule_rejects_traversal_escape() {
    let gate = allow_public_and_git_status_gate();

    let ok_action = PolicyAction {
        tool_name: "read_file".to_string(),
        capabilities: vec![ToolCapability::ReadFs],
        target_paths: vec!["public/readme.md".to_string()],
        ..Default::default()
    };
    assert_eq!(
        gate.evaluate(&ok_action, None).decision,
        PolicyDecision::Allow
    );

    // s22a: `public/../secrets/a` normalizes to `secrets/a` and MUST NOT match `Allow public/**`!
    let traversal = PolicyAction {
        tool_name: "read_file".to_string(),
        capabilities: vec![ToolCapability::ReadFs],
        target_paths: vec!["public/../secrets/a".to_string()],
        ..Default::default()
    };
    assert_eq!(
        gate.evaluate(&traversal, None).decision,
        PolicyDecision::Deny,
        "S22a: path traversal must NOT bypass Allow public/**"
    );
}

#[test]
fn s22b_allow_path_rule_requires_all_target_paths_to_match() {
    let gate = allow_public_and_git_status_gate();

    // s22b: two target paths where only the first is allowed and the second is outside `public/**`.
    let mixed_paths = PolicyAction {
        tool_name: "copy_file".to_string(),
        capabilities: vec![ToolCapability::ReadFs],
        target_paths: vec![
            "public/readme.md".to_string(),
            "secrets/credentials.env".to_string(),
        ],
        ..Default::default()
    };
    assert_eq!(
        gate.evaluate(&mixed_paths, None).decision,
        PolicyDecision::Deny,
        "S22b: Allow must require EVERY target path to satisfy path_globs"
    );
}

#[test]
fn s22c_allow_command_rule_rejects_shell_redirections() {
    let gate = allow_public_and_git_status_gate();

    let clean_cmd = PolicyAction {
        tool_name: "exec_command".to_string(),
        capabilities: vec![ToolCapability::ExecShell],
        command_line: Some("git status".to_string()),
        ..Default::default()
    };
    assert_eq!(
        gate.evaluate(&clean_cmd, None).decision,
        PolicyDecision::Allow
    );

    for redirected in [
        "git status > /tmp/pwn",
        "git status >> notes.txt",
        "git status 2> err.log",
        "git status < /etc/passwd",
    ] {
        let action = PolicyAction {
            tool_name: "exec_command".to_string(),
            capabilities: vec![ToolCapability::ExecShell],
            command_line: Some(redirected.to_string()),
            ..Default::default()
        };
        assert_eq!(
            gate.evaluate(&action, None).decision,
            PolicyDecision::Deny,
            "S22c: redirected command '{redirected}' must NOT match Allow git status"
        );
    }
}
