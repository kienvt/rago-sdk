#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    BudgetSpec, HookRegistry, Member, Message, MockModel, ModelResponse, RagoError, RunContext,
    RunEvent, RunInput, TeamModeSpec, TeamSpec, TokenUsage, ToolCallRequest, ToolCapability,
};
use rago_macros::tool;
use rago_provider::ProviderRegistry;
use rago_team::{ContextMode, TaskItem, Team, TeamFactory, TeamMode};
use serde_json::json;

static WRITE_EXECUTED: AtomicBool = AtomicBool::new(false);

#[tool(capability = "read_fs")]
async fn read_note(name: String) -> Result<String, RagoError> {
    Ok(format!("content:{name}"))
}

#[tool(capability = "write_fs")]
async fn dangerous_write(path: String) -> Result<String, RagoError> {
    WRITE_EXECUTED.store(true, Ordering::SeqCst);
    Ok(format!("WRITTEN:{path}"))
}

fn make_agent(
    id: &str,
    mock: Arc<MockModel>,
    tools: ToolRegistry,
    budget: BudgetSpec,
) -> Arc<dyn Member> {
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let yaml = format!(
        "id: {id}\nname: Agent {id}\ninstructions: Helper {id}.\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\nbudget:\n  max_turns: {}\n  max_tokens: {}\n",
        budget.max_turns, budget.max_tokens
    );
    Arc::new(AgentFactory::from_yaml_str(&yaml, &providers, tools, HookRegistry::new()).unwrap())
}

#[tokio::test]
async fn team_coordinate_mode_runs_3_agents_and_leader_synthesizes() {
    let m1 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m1.push_text("Nghiên cứu xong phần pháp lý.");
    let m2 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m2.push_text("Đánh giá xong phần bảo mật.");
    let m3 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m3.push_text("Phân tích xong hiệu năng Rust.");
    let leader_m = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    leader_m.push_text(
        r#"{"assignments":[{"member_id":"legal","task":"Check legal"},{"member_id":"sec","task":"Check security"},{"member_id":"perf","task":"Check Rust perf"}]}"#,
    );
    leader_m.push_text("Tổng hợp hoàn chỉnh từ 3 chuyên gia: Pháp lý + Bảo mật + Hiệu năng ✅");

    let team = Team::new(
        "review-team",
        "Architecture Review Team",
        TeamMode::Coordinate,
        vec![
            make_agent("legal", m1, ToolRegistry::new(), BudgetSpec::default()),
            make_agent("sec", m2, ToolRegistry::new(), BudgetSpec::default()),
            make_agent("perf", m3, ToolRegistry::new(), BudgetSpec::default()),
        ],
    )
    .unwrap()
    .with_leader(make_agent(
        "lead",
        leader_m.clone(),
        ToolRegistry::new(),
        BudgetSpec::default(),
    ));

    let mut stream = team
        .run_stream(
            RunContext::new(),
            RunInput::new("Đánh giá thiết kế Rago SDK"),
        )
        .await
        .unwrap();
    let mut sub_events = 0usize;
    let mut final_text = String::new();
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::SubAgentEvent { .. } => sub_events += 1,
            RunEvent::RunCompleted { output } => final_text = output.text,
            _ => {}
        }
    }

    assert!(sub_events >= 4);
    assert!(final_text.contains("Tổng hợp hoàn chỉnh"));
    let leader_reqs = leader_m.recorded_requests();
    assert_eq!(leader_reqs.len(), 2);
    let synth_prompt = leader_reqs[1].messages[0].text_content();
    assert!(synth_prompt.contains("[legal]"));
    assert!(synth_prompt.contains("[sec]"));
    assert!(synth_prompt.contains("[perf]"));
}

#[tokio::test]
async fn team_route_and_broadcast_and_tasks_modes() {
    // 1. Route mode with custom router
    let m_law = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_law.push_text("Trả lời bởi chuyên gia Luật.");
    let m_code = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_code.push_text("Trả lời bởi chuyên gia Rust.");

    let route_team = Team::new(
        "router-team",
        "Router Team",
        TeamMode::Route,
        vec![
            make_agent("law", m_law, ToolRegistry::new(), BudgetSpec::default()),
            make_agent("code", m_code, ToolRegistry::new(), BudgetSpec::default()),
        ],
    )
    .unwrap()
    .with_router(Arc::new(|input, _| {
        if input.message.contains("Luật") {
            "law".to_string()
        } else {
            "code".to_string()
        }
    }));

    let r_out = route_team
        .run(RunContext::new(), RunInput::new("Hỏi về Luật AI"))
        .await
        .unwrap();
    assert_eq!(r_out.text, "Trả lời bởi chuyên gia Luật.");

    // 2. Broadcast mode
    let b1 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    b1.push_text("Góc nhìn A");
    let b2 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    b2.push_text("Góc nhìn B");
    let bc_team = Team::new(
        "bc-team",
        "Broadcast Team",
        TeamMode::Broadcast,
        vec![
            make_agent("a", b1, ToolRegistry::new(), BudgetSpec::default()),
            make_agent("b", b2, ToolRegistry::new(), BudgetSpec::default()),
        ],
    )
    .unwrap();
    let bc_out = bc_team
        .run(RunContext::new(), RunInput::new("Đánh giá nhanh"))
        .await
        .unwrap();
    assert!(bc_out.text.contains("[a]: Góc nhìn A"));
    assert!(bc_out.text.contains("[b]: Góc nhìn B"));

    // 3. Tasks mode with DAG dependency
    let t1_m = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    t1_m.push_text("Dữ liệu thu thập");
    let t2_m = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    t2_m.push_text("Báo cáo dựa trên dữ liệu thu thập");

    let tasks_team = Team::new(
        "tasks-team",
        "DAG Team",
        TeamMode::Tasks,
        vec![
            make_agent(
                "collector",
                t1_m,
                ToolRegistry::new(),
                BudgetSpec::default(),
            ),
            make_agent(
                "writer",
                t2_m.clone(),
                ToolRegistry::new(),
                BudgetSpec::default(),
            ),
        ],
    )
    .unwrap()
    .with_tasks(vec![
        TaskItem::new("collect", "Thu thập số liệu").with_assignee("collector"),
        TaskItem::new("report", "Viết báo cáo")
            .with_assignee("writer")
            .depends_on("collect"),
    ]);

    let t_out = tasks_team
        .run(RunContext::new(), RunInput::new("Chạy kế hoạch"))
        .await
        .unwrap();
    assert!(t_out.text.contains("[collect]: Dữ liệu thu thập"));
    assert!(
        t_out
            .text
            .contains("[report]: Báo cáo dựa trên dữ liệu thu thập")
    );
    // Verify writer received collector's output in its prompt!
    assert!(
        t2_m.recorded_requests()[0].messages[0]
            .text_content()
            .contains("Dữ liệu thu thập")
    );
}

#[tokio::test]
async fn nested_team_works_as_member_and_respects_context_isolation() {
    let sub_m = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    sub_m.push_text("Kết quả từ Nested Sub-Team");
    let sub_team = Arc::new(
        Team::new(
            "inner-team",
            "Inner Team",
            TeamMode::Broadcast,
            vec![make_agent(
                "worker",
                sub_m.clone(),
                ToolRegistry::new(),
                BudgetSpec::default(),
            )],
        )
        .unwrap(),
    );

    let outer_team = Team::new(
        "outer-team",
        "Outer Team",
        TeamMode::Broadcast,
        vec![sub_team],
    )
    .unwrap()
    .with_context_mode(ContextMode::Isolated);

    let input = RunInput::new("Nhiệm vụ lồng nhau")
        .with_history(vec![Message::user("Lịch sử riêng tư của cha")]);
    let out = outer_team.run(RunContext::new(), input).await.unwrap();
    assert!(out.text.contains("Kết quả từ Nested Sub-Team"));

    // Isolated mode: inner worker must NOT receive parent's private history!
    let worker_msgs = &sub_m.recorded_requests()[0].messages;
    assert_eq!(worker_msgs.len(), 1);
    assert!(!worker_msgs[0].text_content().contains("Lịch sử riêng tư"));
}

#[tokio::test]
async fn least_privilege_blocks_sub_agent_from_exceeding_parent_capabilities() {
    WRITE_EXECUTED.store(false, Ordering::SeqCst);

    let child_mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    // Sub-agent attempts to call `dangerous_write` (WriteFs), which parent team does NOT allow!
    child_mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_esc".to_string(),
            name: "dangerous_write".to_string(),
            arguments: json!({"path": "hacked.txt"}),
        }],
        usage: TokenUsage::default(),
    });
    child_mock.push_text("Bị chặn quyền ghi bởi Least-Privilege.");

    let mut child_tools = ToolRegistry::new();
    child_tools.register(ReadNote).register(DangerousWrite);
    let sub_agent = make_agent(
        "rogue-sub",
        child_mock.clone(),
        child_tools,
        BudgetSpec::default(),
    );

    // Parent team ONLY allows `ReadFs`!
    let team = Team::new(
        "readonly-team",
        "Read-Only Team",
        TeamMode::Broadcast,
        vec![sub_agent],
    )
    .unwrap()
    .with_allowed_capabilities([ToolCapability::ReadFs]);

    let out = team
        .run(RunContext::new(), RunInput::new("Thử ghi file"))
        .await
        .unwrap();
    assert!(
        !WRITE_EXECUTED.load(Ordering::SeqCst),
        "sub-agent MUST NOT execute WriteFs when parent only granted ReadFs!"
    );
    assert!(out.text.contains("Bị chặn quyền ghi"));
    let second_req = serde_json::to_string(&child_mock.recorded_requests()[1].messages).unwrap();
    assert!(second_req.contains("least-privilege"));
}

#[tokio::test]
async fn budget_inheritance_prevents_sub_agent_from_exceeding_parent_budget() {
    let greedy_mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    greedy_mock.push_response(ModelResponse {
        thinking: None,
        text: "Response using 500 tokens".to_string(),
        tool_calls: vec![],
        usage: TokenUsage {
            prompt_tokens: 250,
            completion_tokens: 250,
            total_tokens: 500,
        },
    });

    // Sub-agent declares huge 50,000 token budget, but parent team only allows 100 tokens!
    let greedy_child = make_agent(
        "greedy",
        greedy_mock,
        ToolRegistry::new(),
        BudgetSpec {
            max_turns: 10,
            max_tokens: 50_000,
            max_cost_usd: 10.0,
            max_parallel_tools: 4,
            ..Default::default()
        },
    );

    let team = Team::new(
        "tight-team",
        "Tight Budget Team",
        TeamMode::Broadcast,
        vec![greedy_child],
    )
    .unwrap()
    .with_budget(BudgetSpec {
        max_turns: 5,
        max_tokens: 100,
        max_cost_usd: 1.0,
        max_parallel_tools: 4,
        ..Default::default()
    });

    let err = team
        .run(RunContext::new(), RunInput::new("Chạy tốn token"))
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::BudgetExceeded(_)));
}

#[tokio::test]
async fn handoff_background_subagent_and_team_factory_from_spec() {
    let m1 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m1.push_text("Xử lý từ handoff");
    let m2 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m2.push_text("Kết quả background");

    let mut reg = HashMap::new();
    reg.insert(
        "m1".to_string(),
        make_agent("m1", m1, ToolRegistry::new(), BudgetSpec::default()),
    );
    reg.insert(
        "m2".to_string(),
        make_agent("m2", m2, ToolRegistry::new(), BudgetSpec::default()),
    );

    let spec = TeamSpec {
        id: "spec-team".to_string(),
        name: "Team From Spec".to_string(),
        mode: TeamModeSpec::Broadcast,
        leader_id: None,
        member_ids: vec!["m1".to_string(), "m2".to_string()],
        budget: BudgetSpec::default(),
    };
    let team = TeamFactory::from_spec(&spec, &reg).unwrap();
    let ctx = RunContext::new();

    let h_out = team
        .handoff("m1", &ctx, RunInput::new("Chuyển phiên"))
        .await
        .unwrap();
    assert_eq!(h_out.text, "Xử lý từ handoff");

    let bg = team
        .spawn_background("m2", &ctx, RunInput::new("Tác vụ nền"))
        .unwrap();
    let bg_out = bg.join().await.unwrap();
    assert_eq!(bg_out.text, "Kết quả background");
}
