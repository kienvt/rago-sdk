#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, BudgetSpec, HookRegistry, Member, MockModel, ModelResponse, RagoError, RunContext,
    RunInput, TaintLevel, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::BudgetTracker;
use rago_team::{
    DelegateToMemberTool, HandoffMode, HandoffRequest, HandoffSignal, HandoffTool, SharedTaskBoard,
    SwarmRunner, TaskItem, Team, TeamMode,
};
use serde_json::json;

fn make_agent(
    id: &str,
    name: &str,
    instructions: &str,
    model: Arc<MockModel>,
    tools: ToolRegistry,
) -> Agent {
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{name}"
instructions: "{instructions}"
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

struct UntrustedDataTool;

#[async_trait]
impl Tool for UntrustedDataTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fetch_web".to_string(),
            description: "external untrusted fetch".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::Network],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::untrusted("external webpage data"))
    }
}

#[tokio::test]
async fn s10_delegate_to_member_propagates_child_untrusted_taint_to_parent() {
    let child_model = Arc::new(MockModel::new("mock", "child"));
    child_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "fetch_web".to_string(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    child_model.push_text("Fetched external content.");

    let mut child_tools = ToolRegistry::new();
    child_tools.register(UntrustedDataTool);
    let child: Arc<dyn Member> = Arc::new(make_agent(
        "researcher",
        "Researcher",
        "Search",
        child_model,
        child_tools,
    ));

    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));
    let delegate = DelegateToMemberTool::new(vec![child], budget).unwrap();

    let out = delegate
        .execute(
            &RunContext::new(),
            json!({"member_id": "researcher", "task_brief": "fetch info"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out.taint,
        TaintLevel::Untrusted,
        "S10: child Untrusted taint MUST propagate back to parent tool output!"
    );
}

#[tokio::test]
async fn s11_swarm_runner_isolates_concurrent_handoff_signals_per_run() {
    let signal = HandoffSignal::new();

    let triage_model = Arc::new(MockModel::new("mock", "triage"));
    triage_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "h1".to_string(),
            name: "transfer_to_billing".to_string(),
            arguments: json!({"reason": "billing", "context_summary": "SECRET_USER_A"}),
        }],
        usage: Default::default(),
    });
    triage_model.push_text("handed off A");

    let billing_model = Arc::new(MockModel::new("mock", "billing"));
    billing_model.push_text("handled A");

    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));
    let billing: Arc<dyn Member> = Arc::new(make_agent(
        "billing",
        "Billing",
        "Handle billing",
        billing_model.clone(),
        ToolRegistry::new(),
    ));

    let handoff = HandoffTool::for_member(
        Arc::clone(&billing),
        budget,
        HandoffMode::Signal(signal.clone()),
    );
    let mut triage_tools = ToolRegistry::new();
    triage_tools.register(handoff);
    let triage: Arc<dyn Member> = Arc::new(make_agent(
        "triage",
        "Triage",
        "Route requests",
        triage_model,
        triage_tools,
    ));

    signal
        .set_for_run(
            "other-user-run",
            HandoffRequest {
                target_member_id: "billing".to_string(),
                reason: "leaked".to_string(),
                handoff_message: Some("LEAKED_OTHER_USER_DATA".to_string()),
            },
        )
        .await;

    let swarm = SwarmRunner::new(
        "support_swarm",
        "Support",
        "triage",
        vec![triage, billing],
        signal.clone(),
    )
    .unwrap();

    let out = swarm
        .run(RunContext::new(), RunInput::new("invoice issue"))
        .await
        .unwrap();
    assert_eq!(out.text, "handled A");

    let other_sig = signal.peek_for_run("other-user-run").await;
    assert!(other_sig.is_some());
    let reqs = billing_model.recorded_requests();
    let prompt_dump = format!("{:?}", reqs[0].messages);
    assert!(prompt_dump.contains("SECRET_USER_A"));
    assert!(!prompt_dump.contains("LEAKED_OTHER_USER_DATA"));
}

#[tokio::test]
async fn s11_team_shared_task_board_isolates_sequential_runs() {
    let worker_model = Arc::new(MockModel::new("mock", "worker"));
    worker_model.push_text("OUTPUT_RUN_1");
    worker_model.push_text("OUTPUT_RUN_2");
    let worker: Arc<dyn Member> = Arc::new(make_agent(
        "worker",
        "Worker",
        "Work",
        worker_model,
        ToolRegistry::new(),
    ));

    let board =
        SharedTaskBoard::new(vec![TaskItem::new("t1", "process").with_assignee("worker")]).unwrap();
    let team = Team::new("task_team", "Task Team", TeamMode::Tasks, vec![worker])
        .unwrap()
        .with_shared_task_board(board);

    let out1 = team
        .run(RunContext::new(), RunInput::new("first"))
        .await
        .unwrap();
    let out2 = team
        .run(RunContext::new(), RunInput::new("second"))
        .await
        .unwrap();

    assert!(out1.text.contains("OUTPUT_RUN_1"));
    assert!(
        out2.text.contains("OUTPUT_RUN_2") && !out2.text.contains("OUTPUT_RUN_1"),
        "S11 VIOLATION: run 2 returned stale result from run 1: {}",
        out2.text
    );
}
