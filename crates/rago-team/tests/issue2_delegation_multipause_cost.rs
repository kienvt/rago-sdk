#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, BudgetSpec, HookRegistry, Member, MockModel, ModelResponse, NoOpAuditExporter,
    RagoError, RunContext, RunEvent, RunInput, TaintLevel, TokenUsage, Tool, ToolCallRequest,
    ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, BudgetTracker, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use rago_team::{DelegateToMemberTool, Team, TeamMode};
use serde_json::json;

struct WriteOpTool {
    name: String,
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteOpTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Mutating tool".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("executed:{}", self.name)))
    }
}

fn make_hitl_worker(
    id: &str,
    tool_name: &str,
    model: Arc<MockModel>,
    hits: Arc<AtomicUsize>,
    storage: Arc<SqliteStore>,
) -> Arc<Agent> {
    let mut tools = ToolRegistry::new();
    tools.register(WriteOpTool {
        name: tool_name.to_string(),
        hits,
    });
    let gate = PolicyGate::from_toml_str(&format!(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-{tool_name}"
decision = "ask"
tools = ["{tool_name}"]
capabilities = ["write_fs"]
"#
    ))
    .unwrap();
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Execute requested write."
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#
    ))
    .unwrap();
    Arc::new(
        Agent::new(spec, model, tools, HookRegistry::new())
            .with_security(SecurityGuard::new(
                gate,
                AuditSink::new(None, Arc::new(NoOpAuditExporter)),
            ))
            .with_storage(storage),
    )
}

#[tokio::test]
async fn i59_delegate_to_member_bubbles_approval_required_to_parent_agent_and_resumes() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let child_hits = Arc::new(AtomicUsize::new(0));

    // Child agent requests a HITL-gated tool, then responds after approval.
    let child_model = Arc::new(MockModel::new("mock", "m"));
    child_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "child_c1".to_string(),
            name: "deploy_prod".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    child_model.push_text("Child deployment succeeded!");
    let child = make_hitl_worker(
        "deployer",
        "deploy_prod",
        child_model,
        child_hits.clone(),
        storage.clone(),
    );

    // Parent agent delegates to `deployer` via `DelegateToMemberTool`.
    let delegate_tool = DelegateToMemberTool::new(
        vec![child as Arc<dyn Member>],
        Arc::new(BudgetTracker::from_spec(&BudgetSpec::default())),
    )
    .unwrap();
    let mut parent_tools = ToolRegistry::new();
    parent_tools.register(delegate_tool);

    let parent_model = Arc::new(MockModel::new("mock", "m"));
    parent_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "p_del_1".to_string(),
            name: "delegate_to_member".to_string(),
            arguments: json!({"member_id": "deployer", "task_brief": "Deploy release"}),
        }],
        usage: TokenUsage::default(),
    });
    parent_model.push_text("Parent confirmed: Child deployment succeeded!");

    let parent_spec = AgentSpec::from_yaml_str(
        r#"
id: parent-59
name: "Parent"
instructions: "Delegate work."
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#,
    )
    .unwrap();
    let parent = Agent::new(
        parent_spec,
        parent_model.clone(),
        parent_tools,
        HookRegistry::new(),
    )
    .with_storage(storage);

    // Step 1: Parent MUST emit ApprovalRequired (NOT swallow it into a tool error string!).
    let mut stream = parent
        .run_stream(RunContext::new(), RunInput::new("Please deploy"))
        .await
        .unwrap();
    let mut parent_cp_id = None;
    let mut completed_prematurely = false;
    while let Some(evt) = stream.next().await {
        match evt {
            Ok(RunEvent::ApprovalRequired { checkpoint_id, .. }) => {
                parent_cp_id = Some(checkpoint_id);
            }
            Ok(RunEvent::RunCompleted { .. }) => {
                completed_prematurely = true;
            }
            _ => {}
        }
    }
    assert!(
        !completed_prematurely,
        "i59: parent must pause for approval, NOT swallow error and complete!"
    );
    let parent_cp_id = parent_cp_id.expect("i59: parent must emit ApprovalRequired");
    assert_eq!(child_hits.load(Ordering::SeqCst), 0);

    // Step 2: Approve on parent checkpoint -> resumes child, executes tool, returns to parent!
    let mut resume_stream = parent
        .resume_stream_with_feedback(
            RunContext::new(),
            &parent_cp_id,
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .unwrap();
    let mut final_text = String::new();
    while let Some(evt) = resume_stream.next().await {
        if let Ok(RunEvent::RunCompleted { output }) = evt {
            final_text = output.text;
        }
    }

    assert_eq!(child_hits.load(Ordering::SeqCst), 1);
    assert!(final_text.contains("Parent confirmed"));
    // Verify parent model's 2nd request saw the child's actual success output, not an error.
    let req2_dump = format!("{:?}", parent_model.recorded_requests()[1].messages);
    assert!(
        req2_dump.contains("Child deployment succeeded!"),
        "i59: parent turn 2 must receive resumed child output: {req2_dump}"
    );
}

#[tokio::test]
async fn i60a_broadcast_with_two_paused_members_approves_both_without_losing_member_b() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));

    let model_a = Arc::new(MockModel::new("mock", "m"));
    model_a.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "ca1".to_string(),
            name: "write_a".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model_a.push_text("OUTPUT_FROM_AGENT_A");

    let model_b = Arc::new(MockModel::new("mock", "m"));
    model_b.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "cb1".to_string(),
            name: "write_b".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model_b.push_text("OUTPUT_FROM_AGENT_B");

    let agent_a = make_hitl_worker(
        "agent_a",
        "write_a",
        model_a,
        hits_a.clone(),
        storage.clone(),
    );
    let agent_b = make_hitl_worker(
        "agent_b",
        "write_b",
        model_b,
        hits_b.clone(),
        storage.clone(),
    );

    let team = Team::new(
        "team-60a",
        "Broadcast Dual Pause",
        TeamMode::Broadcast,
        vec![agent_a as Arc<dyn Member>, agent_b as Arc<dyn Member>],
    )
    .unwrap()
    .with_storage(storage);

    // Run -> pauses with first team checkpoint (holding agent_b in pending_pauses!)
    let mut s1 = team
        .run_stream(RunContext::new(), RunInput::new("Run both writes"))
        .await
        .unwrap();
    let mut cp1 = None;
    while let Some(evt) = s1.next().await {
        if let Ok(RunEvent::ApprovalRequired { checkpoint_id, .. }) = evt {
            cp1 = Some(checkpoint_id);
        }
    }
    let cp1 = cp1.expect("first ApprovalRequired");

    // Approve first member -> MUST pause AGAIN for second member (NOT finish prematurely!).
    let mut s2 = team
        .resume_approval_stream(RunContext::new(), &cp1, "approve_once", None)
        .await
        .unwrap();
    let mut cp2 = None;
    let mut done_after_first = false;
    while let Some(evt) = s2.next().await {
        match evt {
            Ok(RunEvent::ApprovalRequired { checkpoint_id, .. }) => cp2 = Some(checkpoint_id),
            Ok(RunEvent::RunCompleted { .. }) => done_after_first = true,
            _ => {}
        }
    }
    assert!(
        !done_after_first,
        "i60a: approving agent A must NOT prematurely complete team and drop agent B!"
    );
    let cp2 = cp2.expect("i60a: second ApprovalRequired for agent B must be emitted");

    // Approve second member -> completes with BOTH outputs!
    let out = team
        .resume_with_approval(RunContext::new(), &cp2, ApprovalDecision::ApproveOnce, None)
        .await
        .unwrap();
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
    assert!(
        out.text.contains("OUTPUT_FROM_AGENT_A") && out.text.contains("OUTPUT_FROM_AGENT_B"),
        "i60a: final broadcast text must contain BOTH agent A and agent B outputs! got: {}",
        out.text
    );
}

#[tokio::test]
async fn i68_team_and_delegate_tool_accumulate_child_cost_and_enforce_max_cost_usd() {
    // Configure child pricing so 1M prompt tokens = $1000 -> 900 prompt tokens = $0.90 per call!
    let make_priced_worker = |id: &str, prompt_tokens: u64| -> Arc<Agent> {
        let model = Arc::new(MockModel::new("mock", "priced"));
        model.push_response(ModelResponse {
            text: format!("done-{id}"),
            thinking: None,
            tool_calls: Vec::new(),
            usage: TokenUsage {
                prompt_tokens,
                completion_tokens: 0,
                total_tokens: prompt_tokens,
            },
        });
        let spec = AgentSpec::from_yaml_str(&format!(
            r#"
id: {id}
name: "{id}"
instructions: "Work"
model:
  provider: mock
  model_id: priced
  pricing:
    input_per_1m_usd: 1000.0
    output_per_1m_usd: 1000.0
guardian:
  enabled: false
"#
        ))
        .unwrap();
        Arc::new(Agent::new(
            spec,
            model,
            ToolRegistry::new(),
            HookRegistry::new(),
        ))
    };

    // 1. DelegateToMemberTool: two calls of $0.90 each = $1.80 > $1.00 cap -> MUST fail with BudgetExceeded!
    let w1 = make_priced_worker("w1", 900); // $0.90
    let w2 = make_priced_worker("w2", 900); // $0.90
    let delegate = DelegateToMemberTool::new(
        vec![w1 as Arc<dyn Member>, w2 as Arc<dyn Member>],
        Arc::new(BudgetTracker::from_spec(&BudgetSpec {
            max_turns: 10,
            max_tokens: 1_000_000,
            max_cost_usd: 1.0,
            ..Default::default()
        })),
    )
    .unwrap();
    let ctx = RunContext::new();
    delegate
        .execute(&ctx, json!({"member_id": "w1", "task_brief": "job 1"}))
        .await
        .expect("first $0.90 call fits in $1.00 budget");
    let err = delegate
        .execute(&ctx, json!({"member_id": "w2", "task_brief": "job 2"}))
        .await
        .expect_err("i68: cumulative $1.80 MUST fail against $1.00 max_cost_usd!");
    assert!(
        matches!(err, RagoError::BudgetExceeded(_)),
        "expected BudgetExceeded, got {err:?}"
    );

    // 2. Team::Broadcast with max_cost_usd = $1.00 and two $0.90 workers -> MUST fail with BudgetExceeded!
    let tw1 = make_priced_worker("tw1", 900);
    let tw2 = make_priced_worker("tw2", 900);
    let team = Team::new(
        "team-68",
        "Cost Capped Team",
        TeamMode::Broadcast,
        vec![tw1 as Arc<dyn Member>, tw2 as Arc<dyn Member>],
    )
    .unwrap()
    .with_budget(BudgetSpec {
        max_turns: 10,
        max_tokens: 1_000_000,
        max_cost_usd: 1.0,
        ..Default::default()
    });
    let team_err = team
        .run(RunContext::new(), RunInput::new("do expensive work"))
        .await
        .expect_err("i68: Team spending $1.80 MUST fail against $1.00 max_cost_usd!");
    assert!(
        matches!(team_err, RagoError::BudgetExceeded(_)),
        "expected BudgetExceeded on Team, got {team_err:?}"
    );
}
