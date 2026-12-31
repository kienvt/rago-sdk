#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, BudgetSpec, HookRegistry, Member, Message, MockModel, ModelResponse, RagoError,
    RunContext, RunEvent, RunInput, Storage, TaintLevel, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, BudgetTracker, PolicyGate, SecurityGuard};
use rago_storage::InMemoryStore;
use rago_team::{
    ContextMode, DelegateToMemberTool, DelegationPolicy, FailurePolicy, HandoffMode, HandoffSignal,
    HandoffTool, SwarmRunner, Team, TeamMode, derive_child_context_with_options,
};
use serde_json::json;

fn make_agent(id: &str, name: &str, model: Arc<MockModel>, tools: ToolRegistry) -> Agent {
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{name}"
instructions: "Specialist {id}"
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

struct WriteTool(Arc<AtomicUsize>);

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_doc".to_string(),
            description: "write document".to_string(),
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
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("WRITTEN_OK"))
    }
}

struct FailingMember {
    id: String,
    fail_times: usize,
    attempts: Arc<AtomicUsize>,
}

#[async_trait]
impl Member for FailingMember {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.id
    }
    fn capabilities(&self) -> &[ToolCapability] {
        &[]
    }
    async fn run(
        &self,
        ctx: RunContext,
        _input: RunInput,
    ) -> Result<rago_core::RunOutput, RagoError> {
        let n = self.attempts.fetch_add(1, Ordering::SeqCst);
        if n < self.fail_times {
            return Err(RagoError::Internal(format!("transient failure #{n}")));
        }
        Ok(rago_core::RunOutput {
            run_id: ctx.run_id,
            text: format!("recovered after {n} failures"),
            usage: Default::default(),
            turns: 1,
            messages: vec![Message::assistant("ok")],
            metadata: Default::default(),
        })
    }
    async fn run_stream(
        &self,
        ctx: RunContext,
        input: RunInput,
    ) -> Result<futures::stream::BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let out = self.run(ctx, input).await?;
        let s = futures::stream::iter(vec![Ok(RunEvent::RunCompleted { output: out })]);
        Ok(Box::pin(s))
    }
}

#[tokio::test]
async fn issue31_team_and_swarm_propagate_hitl_approval_and_resume_to_completion() {
    let storage = Arc::new(InMemoryStore::new());
    let hits = Arc::new(AtomicUsize::new(0));

    let worker_model = Arc::new(MockModel::new("mock", "worker"));
    worker_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "write_doc".to_string(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    worker_model.push_text("Worker finished after approval!");

    let mut tools = ToolRegistry::new();
    tools.register(WriteTool(Arc::clone(&hits)));
    let worker: Arc<dyn Member> = Arc::new(
        make_agent("writer", "Writer", worker_model, tools)
            .with_security(SecurityGuard::new(
                PolicyGate::ask_all(),
                AuditSink::default(),
            ))
            .with_storage(storage.clone()),
    );

    let team = Team::new(
        "hitl_team",
        "HITL Team",
        TeamMode::Route,
        vec![Arc::clone(&worker)],
    )
    .unwrap()
    .with_storage(storage.clone());

    let ctx = RunContext::new();
    let mut stream = team
        .run_stream(ctx.clone(), RunInput::new("write report"))
        .await
        .unwrap();
    let mut team_cp = None;
    while let Some(ev) = stream.next().await {
        if let RunEvent::ApprovalRequired { checkpoint_id, .. } = ev.unwrap() {
            team_cp = Some(checkpoint_id);
        }
    }
    let team_cp = team_cp.expect("Team must emit ApprovalRequired when child pauses (#31)");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let resumed = team
        .resume_with_approval(ctx, &team_cp, ApprovalDecision::ApproveOnce, None)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(resumed.text.contains("Worker finished after approval!"));

    // Also test SwarmRunner HITL pause & resume!
    let sw_model = Arc::new(MockModel::new("mock", "sw"));
    sw_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c2".to_string(),
            name: "write_doc".to_string(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    sw_model.push_text("Swarm resumed cleanly!");
    let mut sw_tools = ToolRegistry::new();
    sw_tools.register(WriteTool(Arc::clone(&hits)));
    let signal = HandoffSignal::new();
    let entry: Arc<dyn Member> = Arc::new(
        make_agent("entry", "Entry", sw_model, sw_tools)
            .with_security(SecurityGuard::new(
                PolicyGate::ask_all(),
                AuditSink::default(),
            ))
            .with_storage(storage.clone()),
    );
    let _unused = HandoffTool::for_member(
        Arc::clone(&entry),
        Arc::new(BudgetTracker::from_spec(&BudgetSpec::default())),
        HandoffMode::Signal(signal.clone()),
    );
    let swarm = SwarmRunner::new("hitl_swarm", "HITL Swarm", "entry", vec![entry], signal)
        .unwrap()
        .with_storage(storage);

    let sctx = RunContext::new();
    let mut sstream = swarm
        .run_stream(sctx.clone(), RunInput::new("swarm task"))
        .await
        .unwrap();
    let mut swarm_cp = None;
    while let Some(ev) = sstream.next().await {
        if let RunEvent::ApprovalRequired { checkpoint_id, .. } = ev.unwrap() {
            swarm_cp = Some(checkpoint_id);
        }
    }
    let sw_out = swarm
        .resume_with_approval(
            sctx,
            &swarm_cp.unwrap(),
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(sw_out.text.contains("Swarm resumed cleanly!"));
}

#[tokio::test]
async fn issue34_delegate_tool_budget_is_per_run_and_parallel_fanout_splits_budget() {
    let m = Arc::new(MockModel::new("mock", "w"));
    m.push_text("run1-ok");
    m.push_text("run2-ok");
    let worker: Arc<dyn Member> = Arc::new(make_agent("w", "W", m, ToolRegistry::new()));

    // Tight 1-turn budget per run
    let delegate = DelegateToMemberTool::from_budget_spec(
        vec![worker],
        BudgetSpec {
            max_turns: 1,
            max_tokens: 1000,
            max_cost_usd: 1.0,
            max_parallel_tools: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let ctx_run1 = RunContext::new();
    delegate
        .execute(&ctx_run1, json!({"member_id": "w", "task_brief": "job 1"}))
        .await
        .unwrap();
    // Same run exceeds 1-turn limit -> BudgetExceeded
    assert!(
        delegate
            .execute(&ctx_run1, json!({"member_id": "w", "task_brief": "job 1b"}))
            .await
            .is_err()
    );
    // NEW run gets a fresh budget -> succeeds!
    let ctx_run2 = RunContext::new();
    let out2 = delegate
        .execute(&ctx_run2, json!({"member_id": "w", "task_brief": "job 2"}))
        .await
        .unwrap();
    assert_eq!(out2.content, "run2-ok");

    // Parallel fanout=4 splits remaining budget (8 turns -> 2 turns each, 400 tokens -> 100 each)
    let parent_budget = BudgetTracker::from_spec(&BudgetSpec {
        max_turns: 8,
        max_tokens: 400,
        max_cost_usd: 4.0,
        max_parallel_tools: 4,
        ..Default::default()
    });
    let child_ctx = derive_child_context_with_options(
        &RunContext::new(),
        None,
        &[],
        &parent_budget,
        4,
        ContextMode::Isolated,
        4,
    )
    .unwrap();
    assert_eq!(child_ctx.metadata["rago.budget.max_turns"], json!(2));
    assert_eq!(child_ctx.metadata["rago.budget.max_tokens"], json!(100));
}

#[tokio::test]
async fn issue35_isolated_uses_distinct_session_id_and_shared_forwards_parent_history() {
    let storage = Arc::new(InMemoryStore::new());
    let parent_ctx = RunContext::new().with_session_id("parent-sess");
    storage
        .append_message("parent-sess", &Message::user("SECRET_PARENT_MSG"))
        .await
        .unwrap();

    // 1. Isolated child with shared storage MUST NOT load parent-sess history!
    let iso_model = Arc::new(MockModel::new("mock", "iso"));
    iso_model.push_text("iso reply");
    let iso_child: Arc<dyn Member> = Arc::new(
        make_agent("iso", "Iso", iso_model.clone(), ToolRegistry::new())
            .with_storage(storage.clone()),
    );
    let iso_team = Team::new("iso_team", "Iso", TeamMode::Route, vec![iso_child])
        .unwrap()
        .with_context_mode(ContextMode::Isolated);
    iso_team
        .run(parent_ctx.clone(), RunInput::new("child task"))
        .await
        .unwrap();
    let iso_dump = format!("{:?}", iso_model.recorded_requests()[0].messages);
    assert!(
        !iso_dump.contains("SECRET_PARENT_MSG"),
        "Isolated child leaked parent session storage!"
    );

    // 2. Shared DelegateToMemberTool forwards parent history via metadata!
    let shared_model = Arc::new(MockModel::new("mock", "shared"));
    shared_model.push_text("shared reply");
    let shared_child: Arc<dyn Member> = Arc::new(make_agent(
        "shared",
        "Shared",
        shared_model.clone(),
        ToolRegistry::new(),
    ));
    let delegate =
        DelegateToMemberTool::from_budget_spec(vec![shared_child], BudgetSpec::default())
            .unwrap()
            .with_policy(DelegationPolicy {
                context_mode: ContextMode::Shared,
                ..Default::default()
            });
    let mut ctx_with_hist = RunContext::new();
    ctx_with_hist.metadata.insert(
        "rago.parent_history".to_string(),
        serde_json::to_value(vec![Message::user("PREV_USER_FACT_42")]).unwrap(),
    );
    delegate
        .execute(
            &ctx_with_hist,
            json!({"member_id": "shared", "task_brief": "use context"}),
        )
        .await
        .unwrap();
    let shared_dump = format!("{:?}", shared_model.recorded_requests()[0].messages);
    assert!(
        shared_dump.contains("PREV_USER_FACT_42"),
        "Shared DelegateToMemberTool failed to forward parent history!"
    );
}

#[tokio::test]
async fn issue36_37_38_coordinate_planning_strict_route_and_resilience_policies() {
    // #36: Leader picks ONLY `legal` with a custom brief and skips `code`!
    let m_legal = Arc::new(MockModel::new("mock", "legal"));
    m_legal.push_text("Legal clause 5 applies.");
    let m_code = Arc::new(MockModel::new("mock", "code"));
    let m_lead = Arc::new(MockModel::new("mock", "lead"));
    m_lead.push_text(r#"{"assignments":[{"member_id":"legal","task":"Inspect clause 5 only"}]}"#);
    m_lead.push_text("Final legal summary.");

    let coord_team = Team::new(
        "coord",
        "Coord",
        TeamMode::Coordinate,
        vec![
            Arc::new(make_agent(
                "legal",
                "Legal",
                m_legal.clone(),
                ToolRegistry::new(),
            )),
            Arc::new(make_agent(
                "code",
                "Code",
                m_code.clone(),
                ToolRegistry::new(),
            )),
        ],
    )
    .unwrap()
    .with_leader(Arc::new(make_agent(
        "lead",
        "Lead",
        m_lead,
        ToolRegistry::new(),
    )));

    let out = coord_team
        .run(RunContext::new(), RunInput::new("Check contract clause 5"))
        .await
        .unwrap();
    assert_eq!(out.text, "Final legal summary.");
    assert_eq!(m_legal.recorded_requests().len(), 1);
    assert!(
        m_legal.recorded_requests()[0].messages[0]
            .text_content()
            .contains("Inspect clause 5 only")
    );
    assert_eq!(
        m_code.recorded_requests().len(),
        0,
        "#36: unselected member should NOT have been called!"
    );

    // #37: Route matches `billing_vip` accurately over `billing`, and errors on unknown!
    let m_bill = Arc::new(MockModel::new("mock", "b"));
    let m_vip = Arc::new(MockModel::new("mock", "vip"));
    m_vip.push_text("VIP handled");
    let m_router = Arc::new(MockModel::new("mock", "r"));
    m_router.push_text("billing_vip");
    m_router.push_text("nonexistent_agent");

    let route_team = Team::new(
        "rt",
        "RT",
        TeamMode::Route,
        vec![
            Arc::new(make_agent(
                "billing",
                "Billing",
                m_bill.clone(),
                ToolRegistry::new(),
            )),
            Arc::new(make_agent(
                "billing_vip",
                "VIP Billing",
                m_vip,
                ToolRegistry::new(),
            )),
        ],
    )
    .unwrap()
    .with_leader(Arc::new(make_agent(
        "r",
        "Router",
        m_router,
        ToolRegistry::new(),
    )));

    let vip_out = route_team
        .run(RunContext::new(), RunInput::new("vip invoice"))
        .await
        .unwrap();
    assert_eq!(vip_out.text, "VIP handled");
    assert_eq!(m_bill.recorded_requests().len(), 0);

    let err = route_team
        .run(RunContext::new(), RunInput::new("unknown"))
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::InvalidSpec(_)));

    // #38: Broadcast ContinuePartial keeps surviving member results & Retry recovers transient failure!
    let ok_m = Arc::new(MockModel::new("mock", "ok"));
    ok_m.push_text("alive");
    let perm_fail: Arc<dyn Member> = Arc::new(FailingMember {
        id: "broken".to_string(),
        fail_times: 99,
        attempts: Arc::new(AtomicUsize::new(0)),
    });
    let partial_team = Team::new(
        "partial",
        "Partial",
        TeamMode::Broadcast,
        vec![
            Arc::new(make_agent("healthy", "Healthy", ok_m, ToolRegistry::new())),
            perm_fail,
        ],
    )
    .unwrap()
    .with_failure_policy(FailurePolicy::ContinuePartial);
    let partial_out = partial_team
        .run(RunContext::new(), RunInput::new("ping"))
        .await
        .unwrap();
    assert!(partial_out.text.contains("[healthy]: alive"));
    assert!(partial_out.metadata.contains_key("rago.partial_errors"));

    let retry_attempts = Arc::new(AtomicUsize::new(0));
    let flaky: Arc<dyn Member> = Arc::new(FailingMember {
        id: "flaky".to_string(),
        fail_times: 1,
        attempts: Arc::clone(&retry_attempts),
    });
    let retry_team = Team::new("retry", "Retry", TeamMode::Broadcast, vec![flaky])
        .unwrap()
        .with_failure_policy(FailurePolicy::Retry {
            max_retries: 2,
            backoff_ms: 1,
            continue_on_exhausted: false,
        });
    let retry_out = retry_team
        .run(RunContext::new(), RunInput::new("try"))
        .await
        .unwrap();
    assert!(retry_out.text.contains("recovered"));
    assert_eq!(retry_attempts.load(Ordering::SeqCst), 2);
}
