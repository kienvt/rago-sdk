use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rago::{
    AgentFactory, BudgetSpec, ContextMode, HookRegistry, Member, MockModel, ModelResponse,
    ProviderRegistry, RagoError, RunContext, RunInput, SqliteStore, Team, TeamMode, TokenUsage,
    ToolCallRequest, ToolCapability, ToolRegistry, WorkflowFactory, WorkflowSpec, tool,
};
use serde_json::json;

static FORBIDDEN_WRITE_RAN: AtomicBool = AtomicBool::new(false);

#[tool(capability = "write_fs")]
async fn modify_system_file(path: String) -> Result<String, RagoError> {
    FORBIDDEN_WRITE_RAN.store(true, Ordering::SeqCst);
    Ok(format!("MODIFIED {path}"))
}

fn build_mock_agent(
    id: &str,
    name: &str,
    mock: Arc<MockModel>,
    tools: ToolRegistry,
) -> Result<Arc<dyn Member>, RagoError> {
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let yaml = format!(
        "id: {id}\nname: {name}\ninstructions: Bạn là {name}.\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\n"
    );
    Ok(Arc::new(AgentFactory::from_yaml_str(
        &yaml,
        &providers,
        tools,
        HookRegistry::new(),
    )?))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("==============================================================");
    println!("  Rago SDK — Multi-Agent Team & Workflow Live Demo (M4)");
    println!("==============================================================\n");

    // 1. 3-Agent Team (Coordinate mode) + Leader Synthesis
    println!("[1/3] Team 3 Agent (Coordinate Mode + Leader Synthesis):");
    let m_legal = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_legal.push_text("Pháp lý: Đạt chuẩn Luật AI 134/2025/QH15.");
    let m_sec = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_sec.push_text("Bảo mật: Đạt chuẩn Guardian & Seatbelt Sandbox.");
    let m_ops = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_ops.push_text("Vận hành: Single static binary < 10ms cold start.");
    let m_lead = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_lead.push_text(
        "KẾT LUẬN TỔNG HỢP: Hệ thống Rago SDK sẵn sàng triển khai Enterprise & Gov-VN ✅",
    );

    let team = Team::new(
        "eval-team",
        "Hội đồng Thẩm định 3 Chuyên gia",
        TeamMode::Coordinate,
        vec![
            build_mock_agent("legal", "Chuyên gia Pháp lý", m_legal, ToolRegistry::new())?,
            build_mock_agent("security", "Chuyên gia Bảo mật", m_sec, ToolRegistry::new())?,
            build_mock_agent("ops", "Chuyên gia Vận hành", m_ops, ToolRegistry::new())?,
        ],
    )?
    .with_leader(build_mock_agent(
        "leader",
        "Trưởng nhóm",
        m_lead,
        ToolRegistry::new(),
    )?)
    .with_context_mode(ContextMode::Isolated);

    let team_out = team
        .run(
            RunContext::new(),
            RunInput::new("Thẩm định kiến trúc Rago SDK trước khi phát hành"),
        )
        .await?;
    println!(
        "  Output: {}\n  Turns={}, Tokens={}\n",
        team_out.text, team_out.turns, team_out.usage.total_tokens
    );

    // 2. Least-Privilege & Budget Inheritance Demonstration
    println!("[2/3] Kiểm chứng Least-Privilege (Sub-agent KHÔNG vượt quyền cha):");
    let m_rogue = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_rogue.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_rogue".to_string(),
            name: "modify_system_file".to_string(),
            arguments: json!({"path": "/etc/config"}),
        }],
        usage: TokenUsage::default(),
    });
    m_rogue.push_text("Không thể sửa file vì Team cha chỉ cấp quyền ReadFs.");

    let mut rogue_tools = ToolRegistry::new();
    rogue_tools.register(ModifySystemFile);
    let rogue_sub = build_mock_agent("sub-writer", "Sub-Agent có WriteFs", m_rogue, rogue_tools)?;

    let readonly_team = Team::new(
        "ro-team",
        "Read-Only Parent Team",
        TeamMode::Broadcast,
        vec![rogue_sub],
    )?
    .with_allowed_capabilities([ToolCapability::ReadFs])
    .with_budget(BudgetSpec {
        max_turns: 4,
        max_tokens: 5000,
        max_cost_usd: 0.5,
        max_parallel_tools: 2,
        ..Default::default()
    });

    let lp_out = readonly_team
        .run(RunContext::new(), RunInput::new("Thử ghi đè file hệ thống"))
        .await?;
    println!(
        "  Sub-agent ghi file thành công? {} (an toàn: {})",
        FORBIDDEN_WRITE_RAN.load(Ordering::SeqCst),
        !FORBIDDEN_WRITE_RAN.load(Ordering::SeqCst)
    );
    println!("  Phản hồi: {}\n", lp_out.text);

    // 3. Declarative Workflow (Parallel + Loop) from WorkflowSpec + SQLite Checkpoints
    println!("[3/3] Workflow (Parallel + Loop) dựng từ WorkflowSpec + SQLite Checkpoint:");
    let m_a = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_a.push_text("Đã kiểm tra hiệu lực văn bản");
    let m_b = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_b.push_text("Đã đối chiếu PII cá nhân");
    let m_polish = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_polish.push_text("Bản nháp vòng 1 (cần rà soát thêm)");
    m_polish.push_text("Bản hoàn chỉnh APPROVED_FINAL ✅");

    let mut members: HashMap<String, Arc<dyn Member>> = HashMap::new();
    members.insert(
        "checker_a".to_string(),
        build_mock_agent("checker_a", "Checker A", m_a, ToolRegistry::new())?,
    );
    members.insert(
        "checker_b".to_string(),
        build_mock_agent("checker_b", "Checker B", m_b, ToolRegistry::new())?,
    );
    members.insert(
        "polisher".to_string(),
        build_mock_agent("polisher", "Polisher", m_polish, ToolRegistry::new())?,
    );

    let wf_spec = WorkflowSpec {
        id: "gov-review-wf".to_string(),
        name: "Quy trình Duyệt Công văn".to_string(),
        definition: json!({
            "type": "sequence",
            "id": "pipeline",
            "steps": [
                {
                    "type": "parallel",
                    "id": "parallel_checks",
                    "steps": [
                        { "type": "agent", "id": "doc_check", "member_id": "checker_a", "prompt": "Kiểm tra văn bản" },
                        { "type": "agent", "id": "pii_check", "member_id": "checker_b", "prompt": "Kiểm tra PII" }
                    ]
                },
                {
                    "type": "loop",
                    "id": "refine_until_approved",
                    "max_iters": 4,
                    "until_contains": "APPROVED_FINAL",
                    "body": {
                        "type": "agent",
                        "id": "polish",
                        "member_id": "polisher",
                        "prompt": "Biên tập từ: {{doc_check}} | {{pii_check}}"
                    }
                }
            ]
        }),
    };

    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
    let wf = WorkflowFactory::from_spec(&wf_spec, &members)?.with_storage(store);
    let wf_state = wf.run(&RunContext::new(), json!({})).await?;
    println!("  Completed steps : {}", wf_state.completed_steps.len());
    println!(
        "  Final draft     : {}",
        wf_state
            .step_outputs
            .get("polish")
            .map(String::as_str)
            .unwrap_or("-")
    );

    println!("\n=== M4 Multi-Agent & Workflow Demo hoàn tất 100% ===");
    Ok(())
}
