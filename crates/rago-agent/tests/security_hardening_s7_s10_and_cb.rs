#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, Member, MockModel, ModelResponse, Principal,
    RagoError, RunContext, RunEvent, RunInput, TaintLevel, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, CircuitBreaker, PolicyGate, SecurityGuard};
use rago_storage::InMemoryStore;
use serde_json::json;

fn make_ctx(tenant: &str, subject: &str, session: Option<&str>) -> RunContext {
    let mut ctx = RunContext::new().with_tenant_id(tenant);
    if let Some(sid) = session {
        ctx = ctx.with_session_id(sid);
    }
    ctx.principal = Some(Principal {
        subject_id: subject.to_string(),
        tenant_id: tenant.to_string(),
        roles: Vec::new(),
        department_ids: Vec::new(),
        clearance_level: DataClassification::Level1Public,
    });
    ctx
}

fn make_spec(id: &str) -> AgentSpec {
    AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Help"
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: false
"#
    ))
    .unwrap()
}

struct CountingTool {
    name: String,
    cap: ToolCapability,
    taint: TaintLevel,
    calls: Arc<AtomicUsize>,
}

impl CountingTool {
    fn new(name: &str, cap: ToolCapability, taint: TaintLevel) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                name: name.to_string(),
                cap,
                taint,
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "counting test tool".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
            capabilities: vec![self.cap],
            default_taint: self.taint,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = ToolOutput::ok(format!("ran:{}:{args}", self.name));
        out.taint = self.taint;
        Ok(out)
    }
}

#[tokio::test]
async fn s7_approving_first_tool_still_blocks_denied_subsequent_tool_in_same_turn() {
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c1".to_string(),
                name: "ask_tool".to_string(),
                arguments: json!({"cmd": "safe"}),
            },
            ToolCallRequest {
                call_id: "c2".to_string(),
                name: "forbidden_tool".to_string(),
                arguments: json!({"cmd": "rm -rf /"}),
            },
        ],
        usage: Default::default(),
    });
    model.push_text("Done after second tool was denied.");

    let (ask_tool, ask_hits) =
        CountingTool::new("ask_tool", ToolCapability::WriteFs, TaintLevel::Trusted);
    let (deny_tool, deny_hits) = CountingTool::new(
        "forbidden_tool",
        ToolCapability::ExecShell,
        TaintLevel::Trusted,
    );

    let mut tools = ToolRegistry::new();
    tools.register(ask_tool);
    tools.register(deny_tool);

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask_first"
decision = "ask"
tools = ["ask_tool"]
[[rules]]
id = "deny_second"
decision = "deny"
tools = ["forbidden_tool"]
reason = "forbidden by policy"
"#,
    )
    .unwrap();

    let storage = Arc::new(InMemoryStore::new());
    let agent = Agent::new(make_spec("s7"), model, tools, HookRegistry::default())
        .with_security(SecurityGuard::new(policy, AuditSink::default()))
        .with_storage(storage);

    let ctx = make_ctx("t1", "u1", None);
    let mut stream = agent
        .run_stream(ctx.clone(), RunInput::new("Run both tools"))
        .await
        .unwrap();

    let mut cp_id = None;
    while let Some(ev) = stream.next().await {
        if let RunEvent::ApprovalRequired { checkpoint_id, .. } = ev.unwrap() {
            cp_id = Some(checkpoint_id);
        }
    }
    let cp_id = cp_id.expect("expected HITL checkpoint on ask_tool");

    let out = agent
        .resume(ctx, &cp_id, ApprovalDecision::ApproveOnce)
        .await
        .unwrap();
    assert_eq!(ask_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        deny_hits.load(Ordering::SeqCst),
        0,
        "S7 VIOLATION: denied tool executed after approving preceding tool!"
    );
    assert!(out.text.contains("Done"));
}

#[tokio::test]
async fn s8_approve_session_for_user_a_does_not_unlock_user_b_or_different_command() {
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "shell".to_string(),
            arguments: json!({"cmd": "ls"}),
        }],
        usage: Default::default(),
    });
    model.push_text("A done");
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c2".to_string(),
            name: "shell".to_string(),
            arguments: json!({"cmd": "whoami"}),
        }],
        usage: Default::default(),
    });
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c3".to_string(),
            name: "shell".to_string(),
            arguments: json!({"cmd": "ls"}),
        }],
        usage: Default::default(),
    });

    let (shell_tool, hits) =
        CountingTool::new("shell", ToolCapability::ExecShell, TaintLevel::Trusted);
    let mut tools = ToolRegistry::new();
    tools.register(shell_tool);

    let storage = Arc::new(InMemoryStore::new());
    let agent = Agent::new(make_spec("s8"), model, tools, HookRegistry::default())
        .with_security(SecurityGuard::new(
            PolicyGate::ask_all(),
            AuditSink::default(),
        ))
        .with_storage(storage);

    let ctx_a = make_ctx("tenant-a", "alice", Some("sess-a"));
    let mut s1 = agent
        .run_stream(ctx_a.clone(), RunInput::new("run ls"))
        .await
        .unwrap();
    let mut cp1 = None;
    while let Some(ev) = s1.next().await {
        if let RunEvent::ApprovalRequired { checkpoint_id, .. } = ev.unwrap() {
            cp1 = Some(checkpoint_id);
        }
    }
    agent
        .resume(
            ctx_a.clone(),
            &cp1.unwrap(),
            ApprovalDecision::ApproveSession,
        )
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let mut s2 = agent
        .run_stream(ctx_a.clone(), RunInput::new("run whoami"))
        .await
        .unwrap();
    let mut paused_diff_cmd = false;
    while let Some(ev) = s2.next().await {
        if matches!(ev.unwrap(), RunEvent::ApprovalRequired { .. }) {
            paused_diff_cmd = true;
        }
    }
    assert!(
        paused_diff_cmd,
        "S8: different command must NOT reuse ApproveSession"
    );

    let ctx_b = make_ctx("tenant-b", "bob", Some("sess-a"));
    let mut s3 = agent
        .run_stream(ctx_b, RunInput::new("run ls"))
        .await
        .unwrap();
    let mut paused_diff_tenant = false;
    while let Some(ev) = s3.next().await {
        if matches!(ev.unwrap(), RunEvent::ApprovalRequired { .. }) {
            paused_diff_tenant = true;
        }
    }
    assert!(
        paused_diff_tenant,
        "S8: different tenant must NOT reuse ApproveSession"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn s9_checkpoint_freezes_allowed_capabilities_against_privileged_resume() {
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c1".to_string(),
                name: "writer".to_string(),
                arguments: json!({}),
            },
            ToolCallRequest {
                call_id: "c2".to_string(),
                name: "shell".to_string(),
                arguments: json!({}),
            },
        ],
        usage: Default::default(),
    });
    model.push_text("resumed safely");

    let (writer, writer_hits) =
        CountingTool::new("writer", ToolCapability::WriteFs, TaintLevel::Trusted);
    let (shell, shell_hits) =
        CountingTool::new("shell", ToolCapability::ExecShell, TaintLevel::Trusted);
    let mut tools = ToolRegistry::new();
    tools.register(writer);
    tools.register(shell);

    let storage = Arc::new(InMemoryStore::new());
    let agent = Agent::new(make_spec("s9"), model, tools, HookRegistry::default())
        .with_security(SecurityGuard::new(
            PolicyGate::ask_all(),
            AuditSink::default(),
        ))
        .with_storage(storage);

    let mut restricted_ctx = make_ctx("t1", "u1", None);
    restricted_ctx.allowed_capabilities = Some(BTreeSet::from([ToolCapability::WriteFs]));

    let mut stream = agent
        .run_stream(restricted_ctx, RunInput::new("do work"))
        .await
        .unwrap();
    let mut cp_id = None;
    while let Some(ev) = stream.next().await {
        if let RunEvent::ApprovalRequired { checkpoint_id, .. } = ev.unwrap() {
            cp_id = Some(checkpoint_id);
        }
    }

    let wide_resume_ctx = make_ctx("t1", "u1", None);
    let _out = agent
        .resume(
            wide_resume_ctx,
            &cp_id.unwrap(),
            ApprovalDecision::ApproveOnce,
        )
        .await
        .unwrap();

    assert_eq!(writer_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        shell_hits.load(Ordering::SeqCst),
        0,
        "S9 VIOLATION: ExecShell escaped frozen checkpoint capabilities on resume!"
    );
}

#[tokio::test]
async fn issue33_and_s10_per_run_circuit_breaker_and_output_taint_metadata() {
    let model = Arc::new(MockModel::new("mock", "m"));
    for i in 1..=4 {
        model.push_response(ModelResponse {
            text: String::new(),
            thinking: None,
            tool_calls: vec![ToolCallRequest {
                call_id: format!("c{i}"),
                name: "reader".to_string(),
                arguments: json!({"cmd": "same"}),
            }],
            usage: Default::default(),
        });
        model.push_text(format!("ok-{i}"));
    }

    let (reader, hits) = CountingTool::new("reader", ToolCapability::ReadFs, TaintLevel::Untrusted);
    let mut tools = ToolRegistry::new();
    tools.register(reader);

    let sec = SecurityGuard::new(PolicyGate::allow_all(), AuditSink::default())
        .with_circuit_breaker(CircuitBreaker::new(2, 5));
    let agent =
        Agent::new(make_spec("cb"), model, tools, HookRegistry::default()).with_security(sec);

    for i in 1..=4 {
        let out = agent
            .run(RunContext::new(), RunInput::new(format!("user-{i}")))
            .await
            .unwrap();
        assert_eq!(out.text, format!("ok-{i}"));
        let taint: TaintLevel = serde_json::from_value(out.metadata["rago.taint"].clone()).unwrap();
        assert_eq!(taint, TaintLevel::Untrusted);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}
