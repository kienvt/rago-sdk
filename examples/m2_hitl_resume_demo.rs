use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use rago::{
    Agent, AgentFactory, ApprovalDecision, AuditSink, HookRegistry, Member, MockModel,
    ModelResponse, ModelStreamChunk, NoOpAuditExporter, PolicyGate, ProviderRegistry, RagoError,
    RunContext, RunEvent, RunInput, SecurityGuard, SqliteStore, TokenUsage, ToolCallRequest,
    ToolRegistry, tool,
};
use serde_json::json;

/// Đọc tài liệu trong workspace (được PolicyGate cho phép Allow).
#[tool(capability = "read_fs")]
async fn read_doc(path: String) -> Result<String, RagoError> {
    Ok(format!("[Nội dung mẫu của {path}: Dự thảo báo cáo quý 4]"))
}

/// Ghi đè tài liệu trong workspace (bị PolicyGate yêu cầu HITL Ask).
#[tool(capability = "write_fs")]
async fn write_doc(path: String, content: String) -> Result<String, RagoError> {
    Ok(format!("Đã ghi {} bytes vào {path}", content.len()))
}

fn build_demo_agent(mock: Arc<MockModel>, store: Arc<SqliteStore>) -> Result<Agent, RagoError> {
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let mut tools = ToolRegistry::new();
    tools.register(ReadDoc).register(WriteDoc);

    let policy = PolicyGate::from_toml_file("configs/policy.example.toml")?;
    let audit = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let security = SecurityGuard::new(policy, audit);

    let agent = AgentFactory::from_yaml_file(
        "configs/agent.example.yaml",
        &providers,
        tools,
        HookRegistry::new(),
    )?
    .with_security(security)
    .with_storage(store);

    Ok(agent)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut db_path = PathBuf::from("/tmp/rago_hitl_demo.sqlite");
    let mut phase = "demo-all".to_string();
    let mut checkpoint_arg: Option<String> = None;
    let mut decision_arg = ApprovalDecision::ApproveOnce;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--demo-all" => {
                phase = "demo-all".to_string();
                i += 1;
            }
            "--phase" if i + 1 < args.len() => {
                phase = args[i + 1].clone();
                i += 2;
            }
            "--db" if i + 1 < args.len() => {
                db_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--checkpoint" if i + 1 < args.len() => {
                checkpoint_arg = Some(args[i + 1].clone());
                i += 2;
            }
            "--decision" if i + 1 < args.len() => {
                decision_arg = match args[i + 1].as_str() {
                    "session" => ApprovalDecision::ApproveSession,
                    "deny" => ApprovalDecision::Deny,
                    _ => ApprovalDecision::ApproveOnce,
                };
                i += 2;
            }
            _ => i += 1,
        }
    }

    println!("==============================================================");
    println!("  Rago SDK — SQLite HITL Pause & Process-Restart Resume Demo");
    println!("  DB: {}", db_path.display());
    println!("==============================================================\n");

    if phase == "demo-all" {
        let _ = std::fs::remove_file(&db_path);
        let cp_id = run_pause_phase(&db_path).await?;
        println!(
            "\n>>> Mô phỏng RESTART TIẾN TRÌNH (đã drop hoàn toàn Agent #1 & SqliteStore) <<<\n"
        );
        run_resume_phase(&db_path, &cp_id, decision_arg).await?;
        let _ = std::fs::remove_file(&db_path);
    } else if phase == "pause" {
        let cp_id = run_pause_phase(&db_path).await?;
        println!("\nĐể tiếp tục ở tiến trình mới, chạy:");
        println!(
            "  cargo run -p rago-examples --bin m2_hitl_resume_demo -- --phase resume --db {} --checkpoint {cp_id} --decision approve",
            db_path.display()
        );
    } else if phase == "resume" {
        let cp_id = checkpoint_arg.ok_or("missing --checkpoint <id> for --phase resume")?;
        run_resume_phase(&db_path, &cp_id, decision_arg).await?;
    }

    Ok(())
}

async fn run_pause_phase(db_path: &PathBuf) -> Result<String, Box<dyn std::error::Error>> {
    println!(
        "[Process #1] Khởi chạy Agent với PolicyGate (configs/policy.example.toml) + SQLite..."
    );
    let store = Arc::new(SqliteStore::connect_file(db_path).await?);

    let mock1 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock1.push_response(ModelResponse {
        thinking: None,
        text: "Đang đọc tài liệu hiện tại...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_read".to_string(),
            name: "read_doc".to_string(),
            arguments: json!({"path": "docs/bao_cao.md"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 20,
            completion_tokens: 15,
            total_tokens: 35,
        },
    });
    mock1.push_response(ModelResponse {
        thinking: None,
        text: "Chuẩn bị cập nhật báo cáo...".to_string(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_write".to_string(),
            name: "write_doc".to_string(),
            arguments: json!({"path": "docs/bao_cao.md", "content": "Báo cáo đã cập nhật bởi Rago AI"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 30,
            completion_tokens: 18,
            total_tokens: 48,
        },
    });

    let agent1 = build_demo_agent(mock1, store.clone())?;
    let mut stream = agent1
        .run_stream(
            RunContext::new(),
            RunInput::new("Đọc và cập nhật docs/bao_cao.md giúp tôi"),
        )
        .await?;

    let mut paused_cp = None;
    while let Some(evt) = stream.next().await {
        match evt? {
            RunEvent::TextDelta { text } => println!("  [stream] {text}"),
            RunEvent::ToolCallRequested {
                tool_name,
                args_redacted,
                ..
            } => println!("  [tool -> {tool_name}] args={args_redacted}"),
            RunEvent::ToolCallCompleted {
                tool_name,
                is_error,
                ..
            } => println!("  [tool <- {tool_name}] ok={}", !is_error),
            RunEvent::ApprovalRequired {
                checkpoint_id,
                tool_name,
                capability,
                summary,
                ..
            } => {
                println!(
                    "  [HITL REQUIRED] tool={tool_name} cap={capability:?} reason=\"{summary}\""
                );
                println!("  [CHECKPOINT SAVED] checkpoint_id={checkpoint_id}");
                paused_cp = Some(checkpoint_id);
            }
            RunEvent::RunPaused { checkpoint_id } => {
                println!("  [PAUSED] Đã tạm dừng an toàn tại checkpoint {checkpoint_id}");
            }
            _ => {}
        }
    }

    paused_cp.ok_or_else(|| "Agent did not pause as expected".into())
}

async fn run_resume_phase(
    db_path: &PathBuf,
    checkpoint_id: &str,
    decision: ApprovalDecision,
) -> Result<(), Box<dyn std::error::Error>> {
    println!(
        "[Process #2] Mở lại SQLite và resume checkpoint '{checkpoint_id}' với quyết định {decision:?}..."
    );
    let store2 = Arc::new(SqliteStore::connect_file(db_path).await?);

    let mock2 = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock2.push_stream(vec![
        ModelStreamChunk::TextDelta("Hoàn tất! Đã xử lý yêu cầu cập nhật báo cáo ".to_string()),
        ModelStreamChunk::TextDelta("an toàn với Rago AI (OpenAI scrubbed) ✅".to_string()),
        ModelStreamChunk::Usage(TokenUsage {
            prompt_tokens: 45,
            completion_tokens: 20,
            total_tokens: 65,
        }),
        ModelStreamChunk::Done,
    ]);

    let agent2 = build_demo_agent(mock2, store2.clone())?;
    let mut stream = agent2
        .resume_stream(RunContext::new(), checkpoint_id, decision)
        .await?;

    while let Some(evt) = stream.next().await {
        match evt? {
            RunEvent::TextDelta { text } => print!("{text}"),
            RunEvent::ToolCallCompleted {
                tool_name,
                is_error,
                ..
            } => println!("  [resumed tool <- {tool_name}] ok={}", !is_error),
            RunEvent::RunCompleted { output } => {
                println!(
                    "\n\n  [COMPLETED] turns={}, total_tokens={}",
                    output.turns, output.usage.total_tokens
                );
            }
            _ => {}
        }
    }

    let audits = store2.list_audit_logs("default").await?;
    println!(
        "  [SQLITE AUDIT TRAIL] {} bản ghi kiểm toán đã lưu:",
        audits.len()
    );
    for a in audits {
        println!("    - action={} outcome={}", a.action, a.outcome);
    }
    Ok(())
}
