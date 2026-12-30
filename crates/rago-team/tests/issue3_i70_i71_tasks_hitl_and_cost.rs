#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, ModelPricing, ModelResponse, NoOpAuditExporter,
    RagoError, RunContext, RunInput, TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use rago_team::{TaskItem, Team, TeamMode};
use serde_json::json;

struct DangerTool;

#[async_trait]
impl Tool for DangerTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "deploy_step".to_string(),
            description: "Deploy step".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(format!(
            "deployed:{}",
            args["step"].as_str().unwrap_or("ok")
        )))
    }
}

fn make_hitl_agent(
    id: &str,
    step_name: &str,
    final_reply: &str,
    store: Arc<SqliteStore>,
) -> Arc<dyn Member> {
    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-ext"
capabilities = ["external_write"]
decision = "ask"
reason = "Require approval"
"#,
    )
    .unwrap();
    let audit = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let mut tools = ToolRegistry::new();
    tools.register(DangerTool);

    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: format!("c_{step_name}"),
            name: "deploy_step".to_string(),
            arguments: json!({"step": step_name}),
        }],
        usage: TokenUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            total_tokens: 1500,
        },
    });
    model.push_text(final_reply);

    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Execute assigned step."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#
    ))
    .unwrap();

    Arc::new(
        Agent::new(spec, model, tools, HookRegistry::new())
            .with_storage(store)
            .with_security(SecurityGuard::new(policy, audit))
            .with_pricing(ModelPricing {
                input_per_1m_usd: 10.0,
                output_per_1m_usd: 20.0,
            }),
    )
}

fn make_priced_agent(id: &str, reply: &str) -> (Arc<dyn Member>, Arc<MockModel>) {
    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_response(ModelResponse {
        text: reply.to_string(),
        thinking: None,
        tool_calls: Vec::new(),
        usage: TokenUsage {
            prompt_tokens: 10_000,
            completion_tokens: 5_000,
            total_tokens: 15_000,
        },
    });
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Respond concisely."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#
    ))
    .unwrap();
    let agent = Agent::new(
        spec,
        model.clone(),
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_pricing(ModelPricing {
        input_per_1m_usd: 10.0,
        output_per_1m_usd: 20.0,
    });
    (Arc::new(agent), model)
}

#[tokio::test]
async fn i70_tasks_mode_hitl_resumes_multi_pause_wave_and_executes_dependent_waves() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let w1 = make_hitl_agent("worker_a", "step_a", "RESULT_A", store.clone());
    let w2 = make_hitl_agent("worker_b", "step_b", "RESULT_B", store.clone());
    let (w3, w3_model) = make_priced_agent("worker_c", "FINAL_C_COMBINED");

    let tasks = vec![
        TaskItem::new("t1", "Run alpha").with_assignee("worker_a"),
        TaskItem::new("t2", "Run beta").with_assignee("worker_b"),
        TaskItem::new("t3", "Summarize both")
            .with_assignee("worker_c")
            .depends_on("t1")
            .depends_on("t2"),
    ];

    let team = Team::new("dag-team", "DAG Team", TeamMode::Tasks, vec![w1, w2, w3])
        .unwrap()
        .with_tasks(tasks)
        .with_storage(store);

    let ctx = RunContext::new();
    // Wave 1 runs t1 and t2 concurrently -> BOTH pause for HITL!
    let err1 = team
        .run(ctx.clone(), RunInput::new("Execute DAG"))
        .await
        .unwrap_err();
    let cp1 = match err1 {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => panic!("expected first team ApprovalRequired, got {other:?}"),
    };

    // Approve first task -> team MUST pause again for the second concurrent task in wave 1!
    let err2 = team
        .resume_with_approval(ctx.clone(), &cp1, ApprovalDecision::ApproveOnce, None)
        .await
        .unwrap_err();
    let cp2 = match err2 {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => {
            panic!("i70: expected second team ApprovalRequired for sibling task, got {other:?}")
        }
    };

    // Approve second task -> wave 1 finishes, wave 2 (`t3`) MUST execute with t1 & t2 outputs!
    let out = team
        .resume_with_approval(ctx, &cp2, ApprovalDecision::ApproveOnce, None)
        .await
        .unwrap();

    assert!(
        out.text.contains("[t1]: RESULT_A"),
        "missing t1: {}",
        out.text
    );
    assert!(
        out.text.contains("[t2]: RESULT_B"),
        "missing t2: {}",
        out.text
    );
    assert!(
        out.text.contains("[t3]: FINAL_C_COMBINED"),
        "i70: dependent task t3 did not run after resume! text={}",
        out.text
    );

    // Verify w3 actually received dependency context from t1 & t2!
    let w3_reqs = w3_model.recorded_requests();
    assert_eq!(w3_reqs.len(), 1);
    let prompt_to_w3 = w3_reqs[0].messages.last().unwrap().text_content();
    assert!(
        prompt_to_w3.contains("RESULT_A") && prompt_to_w3.contains("RESULT_B"),
        "i70: t3 did not receive completed dependency outputs: {prompt_to_w3}"
    );

    // #71: Accumulated cost across pause/resume must be non-zero in metadata!
    let cost = out
        .metadata
        .get("rago.cost_usd")
        .and_then(|v| v.as_f64())
        .expect("i71: resumed Tasks team must report rago.cost_usd");
    assert!(
        cost > 0.2,
        "expected accumulated cost > 0.2 USD, got {cost}"
    );
}

#[tokio::test]
async fn i71_all_team_modes_propagate_rago_cost_usd_in_output_metadata() {
    // Each priced agent: 10k input @ $10/1M ($0.10) + 5k output @ $20/1M ($0.10) = $0.20 per call.
    // 1. Broadcast (2 members -> $0.40)
    let (b1, _) = make_priced_agent("b1", "ok1");
    let (b2, _) = make_priced_agent("b2", "ok2");
    let broadcast_team = Team::new("t-b", "B", TeamMode::Broadcast, vec![b1, b2]).unwrap();
    let b_out = broadcast_team
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    let b_cost = b_out.metadata["rago.cost_usd"].as_f64().unwrap();
    assert!(
        (b_cost - 0.4).abs() < 1e-6,
        "i71 Broadcast cost expected 0.4, got {b_cost}"
    );

    // 2. Coordinate (2 members, AllMembersThenSynthesize with no leader -> $0.40)
    let (c1, _) = make_priced_agent("c1", "ok1");
    let (c2, _) = make_priced_agent("c2", "ok2");
    let coord_team = Team::new("t-c", "C", TeamMode::Coordinate, vec![c1, c2]).unwrap();
    let c_out = coord_team
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    let c_cost = c_out.metadata["rago.cost_usd"].as_f64().unwrap();
    assert!(
        (c_cost - 0.4).abs() < 1e-6,
        "i71 Coordinate cost expected 0.4, got {c_cost}"
    );

    // 3. Tasks (2 tasks -> $0.40)
    let (t1, _) = make_priced_agent("t1", "ok1");
    let (t2, _) = make_priced_agent("t2", "ok2");
    let tasks_team = Team::new("t-t", "T", TeamMode::Tasks, vec![t1, t2]).unwrap();
    let t_out = tasks_team
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    let t_cost = t_out.metadata["rago.cost_usd"].as_f64().unwrap();
    assert!(
        (t_cost - 0.4).abs() < 1e-6,
        "i71 Tasks cost expected 0.4, got {t_cost}"
    );

    // 4. Route (leader + target -> $0.40)
    let (leader, _) = make_priced_agent("router", "r1");
    let (r1, _) = make_priced_agent("r1", "routed answer");
    let route_team = Team::new("t-r", "R", TeamMode::Route, vec![r1])
        .unwrap()
        .with_leader(leader);
    let r_out = route_team
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    let r_cost = r_out.metadata["rago.cost_usd"].as_f64().unwrap();
    assert!(
        (r_cost - 0.4).abs() < 1e-6,
        "i71 Route cost (leader + target) expected 0.4, got {r_cost}"
    );
}

#[tokio::test]
async fn i91a_team_route_does_not_duplicate_text_deltas_when_target_streams() {
    use futures::StreamExt;
    use rago_core::RunEvent;

    let (target, _) = make_priced_agent("specialist", "Unique routed answer");
    let route_team = Team::new("t-route-91", "Route91", TeamMode::Route, vec![target]).unwrap();
    let mut stream = route_team
        .run_stream(RunContext::new(), RunInput::new("help"))
        .await
        .unwrap();

    let mut streamed_fragments = Vec::new();
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::TextDelta { text } => streamed_fragments.push(text),
            RunEvent::SubAgentEvent { event, .. } => {
                if let RunEvent::TextDelta { text } = *event {
                    streamed_fragments.push(text);
                }
            }
            _ => {}
        }
    }
    let combined: String = streamed_fragments.concat();
    assert_eq!(
        combined, "Unique routed answer",
        "i91a: TeamMode::Route must NOT emit duplicate text deltas; got: {combined:?}"
    );
}
