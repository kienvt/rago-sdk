#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures::stream::StreamExt;
use rago::{
    Agent, AgentSpec, ApprovalDecision, AuditSink, HarnessContext, HookRegistry, Member, MockModel,
    ModelResponse, ModelSpec, NoOpAuditExporter, PolicyGate, ProviderRegistry, RagoError,
    RunContext, RunEvent, RunInput, SecurityGuard, SqliteStore, Storage, TaintLevel, TokenUsage,
    Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput, ToolRegistry,
    all_harness_tools,
};
use rago_cli::{
    ActiveModal, ApprovalPolicy, HarnessAction, HarnessAppState, HarnessRunner, HarnessRuntime,
    InitWizardState, LoadedSettings, LoadedSkillInfo, ModelProfileEntry, ParsedCommand,
    WorkspaceTrustStore, build_unified_diff, format_diagnostics, load_private_dotenv,
    needs_first_run_setup, render_harness, run_diagnostics,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

struct DemoEditTool;

#[async_trait]
impl Tool for DemoEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "edit_file".to_string(),
            description: "Edit a workspace Rust file".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok(format!("Updated {}", args["path"])))
    }
}

#[derive(Debug, Default)]
struct CliOptions {
    provider: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    api_key_env: Option<String>,
    force_mock: bool,
    auto_trust: bool,
    yes_init: bool,
    demo_headless: bool,
    show_help: bool,
    subcommand: Option<String>,
    rest: Vec<String>,
}

fn parse_cli_args(args: &[String]) -> CliOptions {
    let mut opts = CliOptions::default();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                opts.show_help = true;
                return opts;
            }
            "--mock" => opts.force_mock = true,
            "--trust" => opts.auto_trust = true,
            "--yes" | "-y" => opts.yes_init = true,
            "--demo-headless" => opts.demo_headless = true,
            "--provider" | "-p" if i + 1 < args.len() => {
                opts.provider = Some(args[i + 1].clone());
                i += 1;
            }
            "--model" | "-m" if i + 1 < args.len() => {
                opts.model = Some(args[i + 1].clone());
                i += 1;
            }
            "--base-url" if i + 1 < args.len() => {
                opts.base_url = Some(args[i + 1].clone());
                i += 1;
            }
            "--api-key-env" if i + 1 < args.len() => {
                opts.api_key_env = Some(args[i + 1].clone());
                i += 1;
            }
            other => {
                if opts.subcommand.is_none()
                    && matches!(other, "setup" | "init" | "doctor" | "debug-config" | "run")
                {
                    opts.subcommand = Some(other.to_string());
                    opts.rest = args[i + 1..].to_vec();
                    break;
                }
                opts.rest.push(other.to_string());
            }
        }
        i += 1;
    }
    opts
}

fn print_help() {
    println!(
        r#"Rago Coding-Agent Harness (`rago`)

USAGE:
  rago [OPTIONS]                     Mở TUI tương tác (tự mở Setup lần đầu nếu chưa cấu hình LLM)
  rago setup                         Mở màn hình Provider Setup Wizard (OpenAI/Ollama/OpenRouter/DeepSeek/vLLM)
  rago init [--yes]                  Mở màn hình Project Init Wizard (tạo AGENTS.md, .rago/config.toml, custom command)
  rago [OPTIONS] run "<prompt>"      Chạy 1 lượt headless streaming ra stdout
  rago doctor                        Kiểm tra môi trường, API key, OS sandbox
  rago debug-config                  Hiển thị cấu hình 4 tầng & nguồn gốc (provenance)
  rago --demo-headless               Render snapshot TUI với MockModel (không cần API key)

OPTIONS:
  -p, --provider <NAME>       Provider LLM: `openai` (mặc định) hoặc `openai-compat`
  -m, --model <MODEL_ID>      Tên model (vd: `gpt-4o-mini`, `gpt-5-mini`, `qwen2.5-coder:14b`)
      --base-url <URL>        Base URL cho Ollama/vLLM/LM Studio/OpenRouter/LiteLLM
                              (vd: `http://localhost:11434/v1`)
      --api-key-env <VAR>     Tên biến môi trường chứa API key (mặc định: `OPENAI_API_KEY`)
      --trust                 Bỏ qua hộp thoại Workspace Trust cho thư mục hiện tại
      --mock                  Chạy chế độ offline MockModel demo
  -h, --help                  Hiển thị hướng dẫn này

EXAMPLES:
  # 1. Dùng OpenAI thật:
  export OPENAI_API_KEY="sk-..."
  rago --model gpt-4o-mini

  # 2. Dùng Ollama local (miễn phí, không cần API key):
  rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b

  # 3. Dùng OpenRouter / DeepSeek / vLLM có API key:
  export OPENROUTER_API_KEY="sk-or-..."
  rago --provider openai-compat --base-url https://openrouter.ai/api/v1 \
       --api-key-env OPENROUTER_API_KEY --model anthropic/claude-sonnet-4

  # 4. Chạy 1 câu hỏi nhanh trên terminal:
  rago --model gpt-4o-mini run "Giải thích cấu trúc Cargo workspace của repo này"
"#
    );
}

fn resolve_effective_model_spec(opts: &CliOptions, loaded: &LoadedSettings) -> ModelSpec {
    let base_url = opts
        .base_url
        .clone()
        .or_else(|| {
            std::env::var("RAGO_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::var("OPENAI_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
        });

    let mut provider = opts
        .provider
        .clone()
        .or_else(|| {
            std::env::var("RAGO_PROVIDER")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| loaded.settings.model.provider.clone());

    // If user passed `--base-url` (e.g. Ollama / vLLM / OpenRouter) without overriding `--provider`,
    // default cleanly to `openai-compat` (Chat Completions compatible).
    if opts.provider.is_none()
        && std::env::var("RAGO_PROVIDER").is_err()
        && base_url.is_some()
        && provider == "openai"
    {
        provider = "openai-compat".to_string();
    }

    let model_id = opts
        .model
        .clone()
        .or_else(|| std::env::var("RAGO_MODEL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| loaded.settings.model.model_id.clone());

    let api_key_env = opts
        .api_key_env
        .clone()
        .or_else(|| {
            std::env::var("RAGO_API_KEY_ENV")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            // Check if a saved profile in `config.toml` specifies base_url/api_key_env.
            loaded
                .settings
                .model
                .profiles
                .iter()
                .find(|p| p.provider == provider && p.model_id == model_id)
                .and_then(|p| p.api_key_env.clone())
        })
        .or_else(|| {
            if provider == "openai" {
                Some("OPENAI_API_KEY".to_string())
            } else {
                None
            }
        });

    let effective_base_url = base_url.or_else(|| {
        loaded
            .settings
            .model
            .profiles
            .iter()
            .find(|p| p.provider == provider && p.model_id == model_id)
            .and_then(|p| p.base_url.clone())
    });

    ModelSpec {
        provider,
        model_id,
        base_url: effective_base_url,
        api_key_env,
        ..Default::default()
    }
}

fn build_policy_gate_for_mode(approval: ApprovalPolicy) -> Result<PolicyGate, RagoError> {
    let toml_cfg = match approval {
        ApprovalPolicy::Never => {
            r#"
default_decision = "allow"
"#
        }
        ApprovalPolicy::AutoEdit => {
            r#"
default_decision = "allow"
[[rules]]
id = "ask-shell"
decision = "ask"
capabilities = ["exec_shell"]
[[rules]]
id = "ask-external"
decision = "ask"
capabilities = ["network", "external_write"]
"#
        }
        ApprovalPolicy::OnRequest | ApprovalPolicy::DontAsk => {
            r#"
default_decision = "allow"
[[rules]]
id = "ask-writes-and-shell"
decision = "ask"
capabilities = ["write_fs", "exec_shell", "network", "external_write"]
"#
        }
    };
    PolicyGate::from_toml_str(toml_cfg)
}

fn load_workspace_instructions(cwd: &Path) -> String {
    let mut instructions = String::from(
        "Bạn là Rago Coding Agent chạy trong OS Sandbox an toàn. \
         Hãy dùng các tool được cung cấp (`list_dir`, `read_file`, `grep_search`, `edit_file`, `write_file`, `exec_command`) \
         để kiểm tra mã nguồn thực tế trước khi trả lời hoặc chỉnh sửa. \
         Trả lời ngắn gọn, chính xác, theo ngôn ngữ của người dùng.",
    );

    for candidate in ["AGENTS.md", "RAGO.md"] {
        let p = cwd.join(candidate);
        if let Ok(content) = std::fs::read_to_string(&p) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                let mut limit = trimmed.len().min(8_192);
                while limit > 0 && !trimmed.is_char_boundary(limit) {
                    limit -= 1;
                }
                instructions.push_str("\n\n[Workspace Instructions from ");
                instructions.push_str(candidate);
                instructions.push_str("]\n");
                instructions.push_str(&trimmed[..limit]);
                break;
            }
        }
    }
    instructions
}

async fn open_durable_store(cwd: &Path) -> Result<Arc<SqliteStore>, RagoError> {
    let rago_dir = cwd.join(".rago");
    if std::fs::create_dir_all(&rago_dir).is_ok() {
        let db_path = rago_dir.join("rago.db");
        if let Ok(store) = SqliteStore::connect_file(&db_path).await {
            return Ok(Arc::new(store));
        }
    }
    Ok(Arc::new(SqliteStore::connect("sqlite::memory:").await?))
}

async fn build_live_agent(
    cwd: &Path,
    loaded: &LoadedSettings,
    model_spec: ModelSpec,
    providers: &ProviderRegistry,
) -> Result<(Arc<Agent>, Arc<SqliteStore>), RagoError> {
    let model = providers.resolve_model(&model_spec)?;
    let store = open_durable_store(cwd).await?;

    let harness_ctx = Arc::new(
        HarnessContext::new(cwd)?
            .with_network_allowed(loaded.settings.modes.network_access)
            .with_max_output_bytes(loaded.settings.context.max_tool_output_bytes),
    );
    let mut tools = ToolRegistry::new();
    for tool in all_harness_tools(harness_ctx) {
        tools.register_arc(tool);
    }

    let policy = build_policy_gate_for_mode(loaded.settings.modes.approval_policy)?;
    let security = SecurityGuard::new(
        policy,
        AuditSink::new(
            Some(store.clone() as Arc<dyn Storage>),
            Arc::new(NoOpAuditExporter),
        ),
    );

    let spec = AgentSpec {
        id: "rago_cli_live".to_string(),
        name: "Rago Coding Agent".to_string(),
        brand_name: "Rago AI".to_string(),
        instructions: load_workspace_instructions(cwd),
        model: model_spec,
        tools: tools.definitions().into_iter().map(|d| d.name).collect(),
        mcp_servers: Vec::new(),
        skills: Vec::new(),
        policy_profile: None,
        budget: rago::BudgetSpec {
            max_turns: 24,
            max_tokens: (loaded.settings.context.max_context_tokens as u64).saturating_mul(4),
            max_cost_usd: 5.0,
            max_parallel_tools: 6,
        },
        guardian: rago::GuardianSpec {
            enabled: loaded.settings.guardian.enabled,
            block_model_identity: true,
            mask_pii: loaded.settings.guardian.mask_pii,
            canary: loaded.settings.guardian.canary,
            ..Default::default()
        },
        ai_risk_tier: rago::AiRiskTier::Low,
        data_classification: rago::DataClassification::Level1Public,
        strict_grounded: false,
    };

    let agent = Agent::new(spec, model, tools, HookRegistry::default())
        .with_provider_registry(providers.clone())
        .with_security(security)
        .with_storage(store.clone());

    Ok((Arc::new(agent), store))
}

fn build_demo_agent(
    store: Arc<SqliteStore>,
    interactive: bool,
) -> Result<Arc<Agent>, Box<dyn std::error::Error>> {
    let mut tools = ToolRegistry::new();
    tools.register(DemoEditTool);

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
"#,
    )?;
    let security = SecurityGuard::new(
        policy,
        AuditSink::new(
            Some(store.clone() as Arc<dyn Storage>),
            Arc::new(NoOpAuditExporter),
        ),
    );

    let model = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    if interactive {
        for _ in 0..16 {
            model.push_text(
                "# Rago Coding-Agent Harness (Offline Mock Mode) 🚀\n\n- Để nối LLM thật, thoát (`/quit`) rồi chạy:\n  - OpenAI: `export OPENAI_API_KEY=\"sk-...\" && rago --model gpt-4o-mini`\n  - Ollama local: `rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b`\n- Hoặc dùng ngay `/model add openai-compat <model> <base_url>` trong TUI!\n- Gõ `!git status` chạy shell thật trong OS Sandbox, `@Cargo.toml#L1-L20` đính kèm file.",
            );
        }
    } else {
        model.push_response(ModelResponse {
            thinking: None,
            text: "Đang kiểm tra `crates/rago-mcp/src/client.rs` và chuẩn bị thêm timeout..."
                .to_string(),
            tool_calls: vec![ToolCallRequest {
                call_id: "call_edit_1".to_string(),
                name: "edit_file".to_string(),
                arguments: json!({"path": "crates/rago-mcp/src/client.rs"}),
            }],
            usage: TokenUsage {
                prompt_tokens: 910,
                completion_tokens: 180,
                total_tokens: 1090,
            },
        });
        model.push_text(
            "# Hoàn tất cập nhật timeout 🚀\n\n- Đã áp dụng `tokio::time::timeout` cho `McpClient::call_tool`.\n- Toàn bộ test xanh.",
        );
    }

    let spec = AgentSpec::from_yaml_str(
        r#"
id: rago_harness_coder
name: "Rago Coding Agent"
instructions: "Bạn là trợ lý lập trình Rust an toàn và tiết kiệm token."
model:
  provider: openai
  model_id: gpt-5-mini
guardian:
  enabled: true
  mask_pii: true
  canary: true
"#,
    )?;

    Ok(Arc::new(
        Agent::new(spec, model, tools, HookRegistry::default())
            .with_provider_registry(ProviderRegistry::new())
            .with_security(security)
            .with_storage(store),
    ))
}

fn render_snapshot(state: &HarnessAppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let Ok(mut terminal) = Terminal::new(backend);
    let Ok(_) = terminal.draw(|frame| render_harness(frame, state));
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

async fn run_one_shot_cli(
    agent: Arc<Agent>,
    prompt: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = agent
        .run_stream(RunContext::new(), RunInput::new(prompt))
        .await?;
    let mut pending_cp: Option<(String, String)> = None;

    while let Some(evt_res) = stream.next().await {
        match evt_res? {
            RunEvent::TextDelta { text } => {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
            RunEvent::ToolCallRequested {
                tool_name,
                args_redacted,
                ..
            } => {
                eprintln!("\n[tool -> {tool_name}] {args_redacted}");
            }
            RunEvent::ToolCallCompleted {
                tool_name,
                is_error,
                duration_ms,
                ..
            } => {
                let status = if is_error { "error" } else { "ok" };
                eprintln!("[tool <- {tool_name}] {status} ({duration_ms}ms)");
            }
            RunEvent::ApprovalRequired {
                checkpoint_id,
                tool_name,
                summary,
                ..
            } => {
                eprintln!("\n[HITL Approval Required] tool=`{tool_name}` — {summary}");
                pending_cp = Some((checkpoint_id, tool_name));
            }
            RunEvent::RunCompleted { .. } => {
                println!();
            }
            _ => {}
        }
    }

    // Interactive Y/N prompt in headless CLI mode when HITL approval is required.
    while let Some((cp_id, tool_name)) = pending_cp.take() {
        eprint!("Approve `{tool_name}`? [y]es once / [a]lways session / [n]o: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let decision = match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => ApprovalDecision::ApproveOnce,
            "a" | "always" => ApprovalDecision::ApproveSession,
            _ => ApprovalDecision::Deny,
        };
        let mut resumed = agent
            .resume_stream(RunContext::new(), &cp_id, decision)
            .await?;
        while let Some(evt_res) = resumed.next().await {
            match evt_res? {
                RunEvent::TextDelta { text } => {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                }
                RunEvent::ApprovalRequired {
                    checkpoint_id,
                    tool_name,
                    summary,
                    ..
                } => {
                    eprintln!("\n[HITL Approval Required] tool=`{tool_name}` — {summary}");
                    pending_cp = Some((checkpoint_id, tool_name));
                }
                RunEvent::RunCompleted { .. } => println!(),
                _ => {}
            }
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let opts = parse_cli_args(&raw_args);
    if opts.show_help {
        print_help();
        return Ok(());
    }

    // Load private user secrets from `~/.rago/.env` (if previously saved by `rago setup`).
    let _ = load_private_dotenv(None);

    let cwd = std::env::current_dir()?;
    let loaded = LoadedSettings::load_from_env(&cwd)?;
    let providers = ProviderRegistry::new();

    if opts.demo_headless {
        let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
        let agent = build_demo_agent(store, false)?;
        let mut state = HarnessAppState::new(&cwd, loaded);
        state.loaded_skills.push(LoadedSkillInfo {
            name: "rust-async-provider".to_string(),
            namespace: "core".to_string(),
            blake3_short: "9a1f2c".to_string(),
        });

        println!(
            "=== Rago Standalone Coding-Agent Harness (`apps/rago-cli`) — Headless Snapshots ===\n"
        );
        state.push_user_message(
            "Thêm timeout cho @crates/rago-mcp/src/client.rs#L10-L45",
            vec!["@crates/rago-mcp/src/client.rs#L10-L45".to_string()],
        );
        state.apply_run_event(&RunEvent::SubAgentEvent {
            parent_run_id: "r1".to_string(),
            child_agent_id: "reviewer".to_string(),
            event: Box::new(RunEvent::ToolCallRequested {
                call_id: "sub_grep".to_string(),
                tool_name: "grep_search".to_string(),
                args_redacted: json!({"pattern": "call_tool"}),
            }),
        });
        state.apply_run_event(&RunEvent::ToolCallCompleted {
            call_id: "sub_grep".to_string(),
            tool_name: "grep_search".to_string(),
            is_error: false,
            duration_ms: 9,
            output: None,
        });

        let mut stream = agent
            .run_stream(RunContext::new(), RunInput::new("Thêm timeout"))
            .await?;
        while let Some(evt) = stream.next().await {
            state.apply_run_event(&evt?);
        }

        let diff = build_unified_diff(
            "crates/rago-mcp/src/client.rs",
            "let res = client.call_tool(req).await?;",
            "let res = tokio::time::timeout(dur, client.call_tool(req)).await??;",
        );
        if let Some(modal) = &mut state.approval_modal {
            modal.diff_preview = Some(diff.raw_diff.clone());
        }
        state.set_diff_preview(diff);

        println!("--- [Frame 1] HITL Modal + Diff + Sub-Agent Inspector ---");
        println!("{}", render_snapshot(&state, 108, 28));

        let action = state.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        if let HarnessAction::Approve {
            checkpoint_id,
            decision,
            feedback,
        } = action
        {
            let mut resumed = agent
                .resume_stream_with_feedback(RunContext::new(), &checkpoint_id, decision, feedback)
                .await?;
            while let Some(evt) = resumed.next().await {
                state.apply_run_event(&evt?);
            }
        }

        state.execute_command(ParsedCommand::ConfigOpen);
        println!("--- [Frame 2] Interactive /config Modal (6 Mode Axes + Guardian + Vim) ---");
        println!("{}", render_snapshot(&state, 108, 24));

        state.active_modal = ActiveModal::None;
        state.execute_command(ParsedCommand::ModelOpen);
        println!("--- [Frame 3] Interactive /model Registry & Registration Modal ---");
        println!("{}", render_snapshot(&state, 108, 22));

        state.model_modal.close();
        state.active_modal = ActiveModal::SetupWizard;
        println!("--- [Frame 4] Interactive Provider Setup Wizard (`rago setup` / `/setup`) ---");
        println!("{}", render_snapshot(&state, 108, 24));

        state.active_modal = ActiveModal::ProjectInit;
        println!(
            "--- [Frame 5] Interactive Project Init Wizard (`rago init` / `/init --wizard`) ---"
        );
        println!("{}", render_snapshot(&state, 108, 20));
        return Ok(());
    }

    let open_setup_on_start = matches!(opts.subcommand.as_deref(), Some("setup"));
    let open_init_on_start = matches!(opts.subcommand.as_deref(), Some("init"));

    match opts.subcommand.as_deref() {
        Some("init") if opts.yes_init || opts.rest.iter().any(|a| a == "--yes" || a == "-y") => {
            let wiz = InitWizardState::for_workspace(&cwd);
            let actions = wiz.apply(&cwd)?;
            println!("Rago Project Init ({}):", wiz.stack.label());
            for act in actions {
                println!("  • {act}");
            }
            return Ok(());
        }
        Some("doctor") => {
            let checks = run_diagnostics(&loaded, &cwd);
            println!("{}", format_diagnostics(&checks));
            return Ok(());
        }
        Some("debug-config") => {
            println!("{}", loaded.format_debug_report());
            return Ok(());
        }
        Some("run") => {
            let prompt = opts.rest.join(" ");
            if prompt.trim().is_empty() {
                eprintln!("Usage: rago [OPTIONS] run \"<prompt>\"");
                return Ok(());
            }
            if opts.force_mock {
                let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
                let agent = build_demo_agent(store, true)?;
                return run_one_shot_cli(agent, prompt).await;
            }
            let model_spec = resolve_effective_model_spec(&opts, &loaded);
            match build_live_agent(&cwd, &loaded, model_spec.clone(), &providers).await {
                Ok((agent, _store)) => return run_one_shot_cli(agent, prompt).await,
                Err(err) => {
                    eprintln!(
                        "Không thể khởi tạo LLM thật ({}:{}): {err}",
                        model_spec.provider, model_spec.model_id
                    );
                    eprintln!("Gợi ý:");
                    eprintln!(
                        "  • OpenAI: export OPENAI_API_KEY=\"sk-...\" && rago --model gpt-4o-mini run \"...\""
                    );
                    eprintln!(
                        "  • Ollama: rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b run \"...\""
                    );
                    eprintln!("  • Offline test: rago --mock run \"...\"");
                    return Err(err.into());
                }
            }
        }
        _ => {}
    }

    // Default: Interactive TUI connected to REAL LLM + 8 Workspace Harness Tools + `.rago/rago.db`!
    let model_spec = resolve_effective_model_spec(&opts, &loaded);
    let mut state = HarnessAppState::new(&cwd, loaded.clone());

    let (agent, startup_banner) = if opts.force_mock {
        let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
        (
            build_demo_agent(store, true)?,
            "Running in `--mock` offline demo mode (MockModel).".to_string(),
        )
    } else {
        match build_live_agent(&cwd, &loaded, model_spec.clone(), &providers).await {
            Ok((live_agent, _store)) => {
                // Synchronize active model into TUI catalog & status bar.
                let mut profile = ModelProfileEntry::new(
                    &model_spec.provider,
                    &model_spec.model_id,
                    "Active CLI",
                );
                if let Some(url) = &model_spec.base_url {
                    profile = profile.with_base_url(url);
                }
                if let Some(env_var) = &model_spec.api_key_env {
                    profile = profile.with_api_key_env(env_var);
                }
                if let Ok(idx) = state.model_catalog.register_profile(profile) {
                    let _ = state.model_catalog.select_by_index(idx);
                }
                state.loaded_settings.settings.model.provider = model_spec.provider.clone();
                state.loaded_settings.settings.model.model_id = model_spec.model_id.clone();
                state.status.model_label =
                    format!("{}:{}", model_spec.provider, model_spec.model_id);

                let endpoint_note = model_spec
                    .base_url
                    .as_deref()
                    .unwrap_or("default API endpoint");
                (
                    live_agent,
                    format!(
                        "Connected live LLM `{}:{}` ({endpoint_note}) with 8 jailed workspace tools + `.rago/rago.db`.",
                        model_spec.provider, model_spec.model_id
                    ),
                )
            }
            Err(err) => {
                let store = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
                (
                    build_demo_agent(store, true)?,
                    format!(
                        "⚠ Live LLM not connected ({err}). Started in Offline Mock Mode — set `OPENAI_API_KEY` or pass `--provider openai-compat --base-url http://localhost:11434/v1 --model <name>` (or use `/model add` + `/connect`)."
                    ),
                )
            }
        }
    };

    state.push_system_note(startup_banner);

    // Determine initial onboarding screen (Setup Wizard vs Project Init vs Workspace Trust Gate).
    let cli_explicit_provider = opts.provider.is_some() || opts.base_url.is_some();
    if open_setup_on_start {
        state.active_modal = ActiveModal::SetupWizard;
    } else if open_init_on_start {
        state.active_modal = ActiveModal::ProjectInit;
    } else if !opts.force_mock && !cli_explicit_provider && needs_first_run_setup(&loaded, None) {
        state.active_modal = ActiveModal::SetupWizard;
    } else if !opts.force_mock
        && !opts.auto_trust
        && !WorkspaceTrustStore::load(None).is_trusted(&cwd)
    {
        state.active_modal = ActiveModal::WorkspaceTrust;
    }

    let mut runner =
        HarnessRunner::new(HarnessRuntime::Agent(agent), state).with_providers(providers);
    runner.run_interactive().await?;
    Ok(())
}
