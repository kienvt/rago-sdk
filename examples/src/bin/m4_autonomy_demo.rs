use std::sync::Arc;

use rago::{
    Agent, AgentSpec, BudgetSpec, BudgetTracker, DelegateToMemberTool, GraphState, GraphTarget,
    HandoffMode, HandoffSignal, HandoffTool, HookRegistry, Member, MockModel, ModelResponse,
    RunContext, RunInput, SharedTaskBoard, SqliteStore, StateGraphBuilder, Storage, SwarmRunner,
    TaskItem, Team, TeamMode, TokenUsage, Tool, ToolCallRequest, ToolRegistry,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

fn make_agent(
    id: &str,
    name: &str,
    instructions: &str,
    model: Arc<MockModel>,
    tools: Vec<Arc<dyn Tool>>,
) -> Result<Agent, Box<dyn std::error::Error>> {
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
    ))?;
    let mut reg = ToolRegistry::new();
    for t in tools {
        reg.register_arc(t);
    }
    Ok(Agent::new(spec, model, reg, HookRegistry::default()))
}

fn tool_turn(call_id: &str, name: &str, args: serde_json::Value) -> ModelResponse {
    ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: call_id.to_string(),
            name: name.to_string(),
            arguments: args,
        }],
        usage: TokenUsage {
            prompt_tokens: 18,
            completion_tokens: 14,
            total_tokens: 32,
        },
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DeployState {
    code: String,
    attempts: usize,
    passed: bool,
    status: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Rago SDK — Dynamic Multi-Agent Autonomy & Cyclic StateGraph Demo ===\n");

    // 1. Dynamic Supervisor Multi-Round Reflection
    let coder_m = Arc::new(MockModel::new("mock", "coder"));
    coder_m.push_text("v1: uses unwrap()");
    coder_m.push_text("v2: returns Result<T, RagoError>");
    let reviewer_m = Arc::new(MockModel::new("mock", "reviewer"));
    reviewer_m.push_text("REJECT: unwrap() forbidden in library code");
    reviewer_m.push_text("APPROVE: zero panics");

    let coder: Arc<dyn Member> = Arc::new(make_agent(
        "coder",
        "Rust Coder",
        "Implement features",
        coder_m,
        vec![],
    )?);
    let reviewer: Arc<dyn Member> = Arc::new(make_agent(
        "reviewer",
        "Code Reviewer",
        "Audit safety",
        reviewer_m,
        vec![],
    )?);
    let budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));
    let delegate_tool = Arc::new(DelegateToMemberTool::new(vec![coder, reviewer], budget)?);
    let trace = delegate_tool.trace_handle();

    let leader_m = Arc::new(MockModel::new("mock", "leader"));
    leader_m.push_response(tool_turn(
        "d1",
        "delegate_to_member",
        json!({"member_id": "coder", "task_brief": "Write parser"}),
    ));
    leader_m.push_response(tool_turn(
        "d2",
        "delegate_to_member",
        json!({"member_id": "reviewer", "task_brief": "Review v1"}),
    ));
    leader_m.push_response(tool_turn(
        "d3",
        "delegate_to_member",
        json!({"member_id": "coder", "task_brief": "Fix unwrap() per reviewer"}),
    ));
    leader_m.push_response(tool_turn(
        "d4",
        "delegate_to_member",
        json!({"member_id": "reviewer", "task_brief": "Re-verify v2"}),
    ));
    leader_m.push_text("Merged v2 safely after 2 autonomous reflection rounds.");

    let leader = make_agent(
        "leader",
        "Tech Lead",
        "Dynamic supervisor",
        leader_m,
        vec![delegate_tool],
    )?;
    let sup_out = leader
        .run(RunContext::new(), RunInput::new("Ship safe parser"))
        .await?;
    let hops: Vec<String> = trace
        .read()
        .await
        .iter()
        .map(|r| r.member_id.clone())
        .collect();
    println!("[1] Dynamic Supervisor Reflection:");
    println!("    Trace : {:?}", hops);
    println!("    Result: {}\n", sup_out.text);

    // 2. Autonomous Multi-Hop Swarm Handoff
    let signal = HandoffSignal::new();
    let swarm_budget = Arc::new(BudgetTracker::from_spec(&BudgetSpec::default()));
    let billing_m = Arc::new(MockModel::new("mock", "billing"));
    billing_m.push_text("Refund issued + receipt emailed.");
    let billing: Arc<dyn Member> = Arc::new(make_agent(
        "billing",
        "Billing",
        "Handle refunds",
        billing_m,
        vec![],
    )?);
    let triage_m = Arc::new(MockModel::new("mock", "triage"));
    triage_m.push_response(tool_turn(
        "h1",
        "transfer_to_billing",
        json!({"reason": "Duplicate invoice refund request"}),
    ));
    triage_m.push_text("Transferring to Billing.");
    let triage: Arc<dyn Member> = Arc::new(make_agent(
        "triage",
        "Triage",
        "Route tickets",
        triage_m,
        vec![Arc::new(HandoffTool::for_member(
            Arc::clone(&billing),
            swarm_budget,
            HandoffMode::Signal(signal.clone()),
        ))],
    )?);
    let swarm = SwarmRunner::new(
        "support",
        "Support Swarm",
        "triage",
        vec![triage, billing],
        signal,
    )?;
    let swarm_out = swarm
        .run(RunContext::new(), RunInput::new("I was double charged!"))
        .await?;
    println!("[2] Autonomous Swarm Handoff:");
    println!("    Hops  : {:?}", swarm.handoff_trace().await);
    println!("    Result: {}\n", swarm_out.text);

    // 3. Dynamic TaskBoard Re-Planning Mid-Flight
    let board = SharedTaskBoard::new(vec![
        TaskItem::new("t1", "Audit release").with_assignee("auditor"),
    ])?;
    let aud_m = Arc::new(MockModel::new("mock", "auditor"));
    aud_m.push_response(tool_turn(
        "add1",
        "add_task",
        json!({"id": "t2", "description": "Run DB migration", "assignee_id": "ops", "depends_on": ["t1"]}),
    ));
    aud_m.push_text("Added follow-up migration task t2.");
    let auditor = make_agent("auditor", "Auditor", "Audit", aud_m, board.planning_tools())?;
    let ops_m = Arc::new(MockModel::new("mock", "ops"));
    ops_m.push_text("Migration applied cleanly.");
    let ops = make_agent("ops", "Ops", "Deploy", ops_m, vec![])?;
    let dyn_team = Team::new(
        "dyn_tasks",
        "Dynamic Tasks Team",
        TeamMode::Tasks,
        vec![Arc::new(auditor), Arc::new(ops)],
    )?
    .with_shared_task_board(board);
    let task_out = dyn_team
        .run(RunContext::new(), RunInput::new("Run release checklist"))
        .await?;
    println!(
        "[3] Dynamic TaskBoard Mid-Flight Re-Planning:\n{}\n",
        task_out.text
    );

    // 4. Cyclic StateGraph + Time-Travel Forking on SQLite
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
    let graph = StateGraphBuilder::<DeployState>::new("release_graph", "Release Graph")
        .with_storage(store as Arc<dyn Storage>)
        .add_fn_node(
            "build",
            Arc::new(|mut s: GraphState<DeployState>| {
                Box::pin(async move {
                    s.data.attempts += 1;
                    s.data.code = if s.data.attempts == 1 {
                        "buggy".to_string()
                    } else {
                        "clean".to_string()
                    };
                    s.data.passed = s.data.code == "clean";
                    Ok(s)
                })
            }),
        )
        .add_fn_node(
            "deploy",
            Arc::new(|mut s: GraphState<DeployState>| {
                Box::pin(async move {
                    s.data.status = "DEPLOYED".to_string();
                    Ok(s)
                })
            }),
        )
        .set_entry_point("build")
        .add_conditional_edges(
            "build",
            Arc::new(|s| {
                if s.data.passed {
                    GraphTarget::node("deploy")
                } else {
                    GraphTarget::node("build")
                }
            }),
        )
        .add_edge_to_end("deploy")
        .compile()?;

    let orig_ctx = RunContext::new();
    let res = graph.run(&orig_ctx, DeployState::default()).await?;
    let path: Vec<&str> = res.trace.iter().map(|t| t.node_id.as_str()).collect();
    println!("[4] Cyclic StateGraph:");
    println!("    Trace : {:?} -> status={}", path, res.data.status);

    let cp_id = graph.checkpoint_id_for_run(&orig_ctx.run_id);
    let fork_res = graph
        .fork_from_checkpoint(&cp_id, &RunContext::new(), |st, next| {
            st.data.status = "FORKED_CANARY".to_string();
            *next = None;
        })
        .await?;
    println!("    Forked: status={}", fork_res.data.status);

    Ok(())
}
