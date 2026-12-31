#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, BudgetSpec, DataClassification, HookRegistry, Member, MockModel, ModelResponse,
    RagoError, RunContext, RunEvent, RunInput, TaintLevel, TokenUsage, Tool, ToolCallRequest,
    ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::BudgetTracker;
use rago_team::{
    DelegateToMemberTool, DelegationPolicy, HandoffMode, HandoffSignal, HandoffTool,
    NESTING_DEPTH_KEY, SharedTaskBoard, SwarmContextMode, SwarmRunner, TaskItem, TaskStatus, Team,
    TeamMode,
};
use serde_json::json;

fn make_agent(
    id: &str,
    name: &str,
    instructions: &str,
    model: Arc<MockModel>,
    tools: Vec<Arc<dyn Tool>>,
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
    let mut reg = ToolRegistry::new();
    for t in tools {
        reg.register_arc(t);
    }
    Agent::new(spec, model, reg, HookRegistry::default())
}

fn tool_call_turn(call_id: &str, name: &str, args: serde_json::Value) -> ModelResponse {
    ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments: args,
        }],
        usage: TokenUsage {
            prompt_tokens: 20,
            completion_tokens: 15,
            total_tokens: 35,
        },
    }
}

struct StubCapabilityTool {
    name: String,
    capability: ToolCapability,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for StubCapabilityTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: format!("Stub tool requiring {:?}", self.capability),
            parameters_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            capabilities: vec![self.capability],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!(
            "executed {} (taint={:?}, class={:?})",
            self.name, ctx.taint, ctx.data_classification
        )))
    }
}

/// Use Case 1: Dynamic Supervisor Multi-Round Reflection (`Leader -> Coder -> Reviewer -> Coder -> Reviewer -> Final`).
/// Proves the Leader LLM autonomously decides who to call, skips irrelevant specialists (`designer`),
/// inspects Reviewer rejection, and iterates Round 2 with Coder before synthesizing the final response.
#[tokio::test]
async fn uc1_dynamic_supervisor_multi_round_reflection() {
    let coder_model = Arc::new(MockModel::new("mock", "coder"));
    coder_model.push_text("v1: fn parse(s: &str) -> usize { s.parse().unwrap() }");
    coder_model.push_text("v2: fn parse(s: &str) -> Result<usize, ParseIntError> { s.parse() }");

    let reviewer_model = Arc::new(MockModel::new("mock", "reviewer"));
    reviewer_model
        .push_text("REJECT: unwrap() violates Rago no-panic rule. Return Result instead.");
    reviewer_model.push_text("APPROVE: Clean error handling, zero panics.");

    let designer_model = Arc::new(MockModel::new("mock", "designer"));
    designer_model.push_text("SHOULD NEVER BE CALLED");

    let coder: Arc<dyn Member> = Arc::new(make_agent(
        "coder",
        "Rust Coder",
        "Write safe Rust code",
        coder_model.clone(),
        vec![],
    ));
    let reviewer: Arc<dyn Member> = Arc::new(make_agent(
        "reviewer",
        "Security Reviewer",
        "Audit Rust code",
        reviewer_model.clone(),
        vec![],
    ));
    let designer: Arc<dyn Member> = Arc::new(make_agent(
        "designer",
        "UI Designer",
        "Design mockups",
        designer_model.clone(),
        vec![],
    ));

    let shared_budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec {
        max_turns: 16,
        max_tokens: 10_000,
        max_cost_usd: 5.0,
        max_parallel_tools: 4,
        ..Default::default()
    }));

    let delegate_tool = Arc::new(
        DelegateToMemberTool::new(
            vec![
                Arc::clone(&coder),
                Arc::clone(&reviewer),
                Arc::clone(&designer),
            ],
            Arc::clone(&shared_budget),
        )
        .unwrap(),
    );
    let trace_handle = delegate_tool.trace_handle();

    let leader_model = Arc::new(MockModel::new("mock", "leader"));
    // Round 1: Leader asks coder
    leader_model.push_response(tool_call_turn(
        "c1",
        "delegate_to_member",
        json!({"member_id": "coder", "task_brief": "Implement safe integer parser"}),
    ));
    // Round 2: Leader asks reviewer to audit v1
    leader_model.push_response(tool_call_turn(
        "c2",
        "delegate_to_member",
        json!({"member_id": "reviewer", "task_brief": "Audit v1 parser for panics"}),
    ));
    // Round 3: Seeing REJECT, Leader autonomously re-delegates to coder with feedback
    leader_model.push_response(tool_call_turn(
        "c3",
        "delegate_to_member",
        json!({"member_id": "coder", "task_brief": "Remove unwrap() per reviewer feedback"}),
    ));
    // Round 4: Leader re-verifies with reviewer
    leader_model.push_response(tool_call_turn(
        "c4",
        "delegate_to_member",
        json!({"member_id": "reviewer", "task_brief": "Re-audit v2 parser"}),
    ));
    // Final answer after APPROVE
    leader_model.push_text("Completed safely after 2 rounds: v2 approved by reviewer.");

    let leader = make_agent(
        "leader",
        "Engineering Lead",
        "Coordinate specialists dynamically",
        leader_model,
        vec![delegate_tool],
    );

    let out = leader
        .run(
            RunContext::new(),
            RunInput::new("Implement safe parser in Rust"),
        )
        .await
        .unwrap();

    assert!(out.text.contains("v2 approved"));
    let records = trace_handle.read().await.clone();
    let called_ids: Vec<&str> = records.iter().map(|r| r.member_id.as_str()).collect();
    assert_eq!(called_ids, vec!["coder", "reviewer", "coder", "reviewer"]);
    // Designer was never invoked!
    assert!(designer_model.recorded_requests().is_empty());
    // Budget accurately tracked all 4 delegated sub-agent runs (4 * 22 = 88 tokens).
    assert_eq!(shared_budget.snapshot().tokens_used, 88);
    assert_eq!(shared_budget.snapshot().turns_used, 4);
}

/// Use Case 2: Autonomous Multi-Hop Swarm Handoff (`Triage -> TechSupport -> Billing`).
/// Models OpenAI Agents SDK / Swarm customer support where each specialist resolves their part
/// and uses LLM-called `transfer_to_<specialist>` tools to hand off active ownership + history.
#[tokio::test]
async fn uc2_autonomous_multi_hop_swarm_handoff_with_streaming() {
    let signal = HandoffSignal::new();
    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));

    // Billing agent (terminal specialist: no further handoff).
    let billing_model = Arc::new(MockModel::new("mock", "billing"));
    billing_model
        .push_text("Refund #RF-9021 issued for duplicate charge. Crash was already fixed.");
    let billing: Arc<dyn Member> = Arc::new(make_agent(
        "billing",
        "Billing Specialist",
        "Process refunds",
        billing_model.clone(),
        vec![],
    ));

    // Tech support agent: resolves crash, then calls `transfer_to_billing`.
    let tech_model = Arc::new(MockModel::new("mock", "tech"));
    tech_model.push_response(tool_call_turn(
        "h2",
        "transfer_to_billing",
        json!({
            "reason": "Crash resolved by cache reset; customer also needs duplicate charge refund",
            "context_summary": "App crash fixed (ticket #TK-44). Please refund duplicate invoice."
        }),
    ));
    tech_model.push_text("Handing over to Billing for the refund.");
    let tech: Arc<dyn Member> = Arc::new(make_agent(
        "tech_support",
        "Tech Support",
        "Fix app crashes",
        tech_model,
        vec![Arc::new(HandoffTool::for_member(
            Arc::clone(&billing),
            Arc::clone(&budget),
            HandoffMode::Signal(signal.clone()),
        ))],
    ));

    // Triage agent: classifies dual issue and calls `transfer_to_tech_support`.
    let triage_model = Arc::new(MockModel::new("mock", "triage"));
    triage_model.push_response(tool_call_turn(
        "h1",
        "transfer_to_tech_support",
        json!({
            "reason": "Customer reports crash first, then billing issue",
            "context_summary": "Resolve crash first, then forward to billing."
        }),
    ));
    triage_model.push_text("Routing to Tech Support now.");
    let triage: Arc<dyn Member> = Arc::new(make_agent(
        "triage",
        "Frontline Triage",
        "Route customer issues",
        triage_model,
        vec![Arc::new(HandoffTool::for_member(
            Arc::clone(&tech),
            Arc::clone(&budget),
            HandoffMode::Signal(signal.clone()),
        ))],
    ));

    let swarm = SwarmRunner::new(
        "support_swarm",
        "Customer Support Swarm",
        "triage",
        vec![triage, tech, billing],
        signal,
    )
    .unwrap()
    .with_max_handoffs(5);

    let mut stream = swarm
        .run_stream(
            RunContext::new(),
            RunInput::new("My app crashed on checkout and charged my card twice!"),
        )
        .await
        .unwrap();

    let mut sub_events = 0usize;
    let mut final_out = None;
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::SubAgentEvent { .. } => sub_events += 1,
            RunEvent::RunCompleted { output } => final_out = Some(output),
            _ => {}
        }
    }

    let out = final_out.expect("swarm must emit RunCompleted");
    assert!(out.text.contains("Refund #RF-9021"));
    assert!(
        sub_events >= 3,
        "expected forwarded SubAgentEvents from all 3 hops"
    );
    assert_eq!(
        swarm.handoff_trace().await,
        vec!["triage", "tech_support", "billing"]
    );
    assert_eq!(
        out.metadata["rago.swarm.trace"],
        json!(["triage", "tech_support", "billing"])
    );
    // Verify Billing received conversation history from earlier hops.
    let billing_reqs = billing_model.recorded_requests();
    assert_eq!(billing_reqs.len(), 1);
    assert!(
        billing_reqs[0].messages.len() >= 4,
        "billing should see carried conversation history from triage + tech_support"
    );
}

/// Use Case 3: Swarm Ping-Pong Infinite Handoff Guard (`max_handoffs` prevents runaway loops).
#[tokio::test]
async fn uc3_swarm_blocks_infinite_ping_pong_handoffs() {
    let signal = HandoffSignal::new();
    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));

    let m_a = Arc::new(MockModel::new("mock", "a"));
    let m_b = Arc::new(MockModel::new("mock", "b"));
    for i in 0..4 {
        m_a.push_response(tool_call_turn(
            &format!("ab_{i}"),
            "transfer_to_member",
            json!({"target_member_id": "agent_b", "reason": "ping"}),
        ));
        m_a.push_text("to b");
        m_b.push_response(tool_call_turn(
            &format!("ba_{i}"),
            "transfer_to_member",
            json!({"target_member_id": "agent_a", "reason": "pong"}),
        ));
        m_b.push_text("to a");
    }

    let dummy_a: Arc<dyn Member> = Arc::new(make_agent(
        "agent_a",
        "Agent A",
        "ping",
        Arc::new(MockModel::new("mock", "stub")),
        vec![],
    ));
    let dummy_b: Arc<dyn Member> = Arc::new(make_agent(
        "agent_b",
        "Agent B",
        "pong",
        Arc::new(MockModel::new("mock", "stub")),
        vec![],
    ));

    let router_tool = Arc::new(
        HandoffTool::router(
            vec![dummy_a, dummy_b],
            budget,
            HandoffMode::Signal(signal.clone()),
        )
        .unwrap(),
    );

    let agent_a: Arc<dyn Member> = Arc::new(make_agent(
        "agent_a",
        "Agent A",
        "ping",
        m_a,
        vec![Arc::clone(&router_tool) as Arc<dyn Tool>],
    ));
    let agent_b: Arc<dyn Member> = Arc::new(make_agent(
        "agent_b",
        "Agent B",
        "pong",
        m_b,
        vec![router_tool as Arc<dyn Tool>],
    ));

    let swarm = SwarmRunner::new(
        "ping_pong",
        "Ping Pong",
        "agent_a",
        vec![agent_a, agent_b],
        signal,
    )
    .unwrap()
    .with_max_handoffs(2);

    let err = swarm
        .run(RunContext::new(), RunInput::new("start"))
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::BudgetExceeded(_)));
}

/// Use Case 4: Security Invariants Under Dynamic Delegation (Least-Privilege, Taint, Classification, Depth).
#[tokio::test]
async fn uc4_dynamic_delegation_enforces_least_privilege_taint_and_depth() {
    let read_calls = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));

    let read_tool: Arc<dyn Tool> = Arc::new(StubCapabilityTool {
        name: "read_doc".to_string(),
        capability: ToolCapability::ReadFs,
        calls: Arc::clone(&read_calls),
    });
    let write_tool: Arc<dyn Tool> = Arc::new(StubCapabilityTool {
        name: "delete_doc".to_string(),
        capability: ToolCapability::WriteFs,
        calls: Arc::clone(&write_calls),
    });

    // Sub-agent tries BOTH ReadFs and WriteFs, but parent only grants {ReadFs}.
    let worker_model = Arc::new(MockModel::new("mock", "worker"));
    worker_model.push_response(tool_call_turn("r1", "read_doc", json!({})));
    worker_model.push_response(tool_call_turn("w1", "delete_doc", json!({})));
    worker_model.push_text("done");

    let worker: Arc<dyn Member> = Arc::new(make_agent(
        "worker",
        "Worker",
        "Read & write",
        worker_model.clone(),
        vec![read_tool, write_tool],
    ));

    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));
    let delegate = DelegateToMemberTool::new(vec![worker], budget)
        .unwrap()
        .with_policy(DelegationPolicy {
            allowed_capabilities: Some(BTreeSet::from([
                ToolCapability::ReadFs,
                ToolCapability::WriteFs,
            ])),
            max_nesting_depth: 2,
            ..DelegationPolicy::default()
        });

    let mut parent_ctx = RunContext::new();
    parent_ctx.allowed_capabilities = Some(BTreeSet::from([ToolCapability::ReadFs]));
    parent_ctx.elevate_taint(TaintLevel::Untrusted);
    parent_ctx.elevate_data_classification(DataClassification::Level4Secret);

    // Intersection is {ReadFs} ONLY -> read_doc succeeds, delete_doc MUST be blocked by least-privilege!
    let out = delegate
        .execute(
            &parent_ctx,
            json!({"member_id": "worker", "task_brief": "read then delete"}),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "done");
    assert_eq!(read_calls.load(Ordering::SeqCst), 1);
    assert_eq!(write_calls.load(Ordering::SeqCst), 0);

    // Confirm monotonic TaintLevel + DataClassification AND least-privilege denial message in worker trace.
    let worker_reqs = worker_model.recorded_requests();
    let last_msgs = format!("{:?}", worker_reqs.last().unwrap().messages);
    assert!(last_msgs.contains("taint=Untrusted"));
    assert!(last_msgs.contains("class=Level4Secret"));
    assert!(last_msgs.contains("not permitted by parent least-privilege context"));

    // Verify nesting depth guard blocks delegation when already at max_nesting_depth.
    let mut deep_ctx = RunContext::new();
    deep_ctx
        .metadata
        .insert(NESTING_DEPTH_KEY.to_string(), json!(2));
    let depth_err = delegate
        .execute(
            &deep_ctx,
            json!({"member_id": "worker", "task_brief": "too deep"}),
        )
        .await
        .unwrap_err();
    assert!(matches!(depth_err, RagoError::BudgetExceeded(_)));
}

/// Use Case 5: Dynamic TaskBoard Mid-Flight Re-Planning (`TeamMode::Tasks`).
/// Starts with ONLY 1 task (`t1: audit`). During execution, the auditor discovers a missing DB
/// migration and dynamically invokes `add_task` to schedule `t2` (depends on `t1`) and `t3`
/// (depends on `t2`). `TeamMode::Tasks` seamlessly executes Wave 2 and Wave 3 in DAG order!
#[tokio::test]
async fn uc5_dynamic_taskboard_replanning_mid_flight() {
    let board = SharedTaskBoard::new(vec![
        TaskItem::new("t1", "Audit repository for release readiness").with_assignee("auditor"),
    ])
    .unwrap();

    // Auditor runs t1, dynamically schedules t2 (migrator) and t3 (verifier) depending on t1 -> t2.
    let auditor_model = Arc::new(MockModel::new("mock", "auditor"));
    auditor_model.push_response(tool_call_turn(
        "add_1",
        "add_task",
        json!({
            "id": "t2",
            "description": "Write missing 0002_audit_index.sql migration",
            "assignee_id": "migrator",
            "depends_on": ["t1"]
        }),
    ));
    auditor_model.push_response(tool_call_turn(
        "add_2",
        "add_task",
        json!({
            "id": "t3",
            "description": "Verify migration applies cleanly",
            "assignee_id": "verifier",
            "depends_on": ["t2"]
        }),
    ));
    auditor_model.push_text("Audit found missing migration; scheduled t2 and t3 dynamically.");

    let auditor_agent = make_agent(
        "auditor",
        "Release Auditor",
        "Audit and dynamically add follow-up tasks",
        auditor_model,
        board.planning_tools(),
    );

    let migrator_model = Arc::new(MockModel::new("mock", "migrator"));
    migrator_model.push_text("Created 0002_audit_index.sql");
    let migrator = make_agent(
        "migrator",
        "DB Migrator",
        "Write SQL migrations",
        migrator_model,
        vec![],
    );

    let verifier_model = Arc::new(MockModel::new("mock", "verifier"));
    verifier_model.push_text("Migration verified: 0 errors.");
    let verifier = make_agent(
        "verifier",
        "QA Verifier",
        "Verify migrations",
        verifier_model.clone(),
        vec![],
    );

    let team = Team::new(
        "release_team",
        "Dynamic Release Team",
        TeamMode::Tasks,
        vec![
            Arc::new(auditor_agent),
            Arc::new(migrator),
            Arc::new(verifier),
        ],
    )
    .unwrap()
    .with_shared_task_board(board.clone());

    let out = team
        .run(RunContext::new(), RunInput::new("Prepare v2.0 release"))
        .await
        .unwrap();

    assert!(out.text.contains("[t1]:"));
    assert!(out.text.contains("[t2]: Created 0002_audit_index.sql"));
    assert!(out.text.contains("[t3]: Migration verified: 0 errors."));

    let final_items = board.items().await;
    assert_eq!(final_items.len(), 3);
    assert!(final_items.iter().all(|t| t.status == TaskStatus::Done));

    // Verify t3 received t2's output in its dependency context.
    let verifier_reqs = verifier_model.recorded_requests();
    assert_eq!(verifier_reqs.len(), 1);
    let verifier_prompt = format!("{:?}", verifier_reqs[0].messages);
    assert!(verifier_prompt.contains("0002_audit_index.sql"));
}

/// Use Case 6: Budget Exhaustion Stops Runaway Dynamic Delegation Cleanly.
#[tokio::test]
async fn uc6_dynamic_delegation_enforces_shared_budget_cap() {
    let worker_model = Arc::new(MockModel::new("mock", "w"));
    worker_model.push_text("step 1");
    worker_model.push_text("step 2");
    worker_model.push_text("step 3");
    let worker: Arc<dyn Member> =
        Arc::new(make_agent("worker", "Worker", "Work", worker_model, vec![]));

    // Only 2 total turns allowed across the team.
    let tight_budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec {
        max_turns: 2,
        max_tokens: 1000,
        max_cost_usd: 1.0,
        max_parallel_tools: 2,
        ..Default::default()
    }));
    let delegate = DelegateToMemberTool::new(vec![worker], tight_budget).unwrap();
    let ctx = RunContext::new();

    // Calls 1 & 2 succeed; Call 3 hits 0 remaining turns and fails closed with BudgetExceeded!
    delegate
        .execute(&ctx, json!({"member_id": "worker", "task_brief": "job 1"}))
        .await
        .unwrap();
    delegate
        .execute(&ctx, json!({"member_id": "worker", "task_brief": "job 2"}))
        .await
        .unwrap();
    let err = delegate
        .execute(&ctx, json!({"member_id": "worker", "task_brief": "job 3"}))
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::BudgetExceeded(_)));
}

/// Use Case 7: Token-Lean `SwarmContextMode::SummaryOnly` prevents multi-hop history bloat.
#[tokio::test]
async fn uc7_swarm_summary_only_mode_avoids_multi_hop_history_bloat() {
    let signal = HandoffSignal::new();
    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));

    let billing_model = Arc::new(MockModel::new("mock", "billing"));
    billing_model.push_text("Refund processed cleanly.");
    let billing: Arc<dyn Member> = Arc::new(make_agent(
        "billing",
        "Billing",
        "Process refunds",
        billing_model.clone(),
        vec![],
    ));

    let triage_model = Arc::new(MockModel::new("mock", "triage"));
    triage_model.push_response(tool_call_turn(
        "h1",
        "transfer_to_billing",
        json!({
            "reason": "Duplicate payment",
            "context_summary": "Order #882 charged twice; issue 1 refund."
        }),
    ));
    triage_model.push_text("Long verbose triage notes ".repeat(50));
    let triage: Arc<dyn Member> = Arc::new(make_agent(
        "triage",
        "Triage",
        "Classify ticket",
        triage_model,
        vec![Arc::new(HandoffTool::for_member(
            Arc::clone(&billing),
            budget,
            HandoffMode::Signal(signal.clone()),
        ))],
    ));

    let swarm = SwarmRunner::new(
        "lean_swarm",
        "Lean Swarm",
        "triage",
        vec![triage, billing],
        signal,
    )
    .unwrap()
    .with_context_mode(SwarmContextMode::SummaryOnly);

    let out = swarm
        .run(RunContext::new(), RunInput::new("Order #882 charged twice"))
        .await
        .unwrap();
    assert!(out.text.contains("Refund processed"));

    // Billing receives ONLY 1 concise user message (no verbose raw history from Triage!).
    let billing_reqs = billing_model.recorded_requests();
    assert_eq!(billing_reqs.len(), 1);
    assert_eq!(billing_reqs[0].messages.len(), 1);
    let msg_text = billing_reqs[0].messages[0].text_content();
    assert!(msg_text.contains("Order #882 charged twice; issue 1 refund."));
    assert!(!msg_text.contains("Long verbose triage notes"));
}
