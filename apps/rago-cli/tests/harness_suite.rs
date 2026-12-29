#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures::stream::StreamExt;
use rago::{
    Agent, AgentSpec, ApprovalDecision, AuditSink, HookRegistry, Member, MockModel, ModelResponse,
    NoOpAuditExporter, PolicyGate, RagoError, RunContext, RunInput, SecurityGuard, SqliteStore,
    Storage, TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition,
    ToolOutput, ToolRegistry,
};
use rago_cli::{
    ActiveModal, ApprovalPolicy, EditorKeymap, HarnessAction, HarnessAppState, LoadedSettings,
    OutputStyle, ParsedCommand, ReasoningEffort, SandboxMode, VimMode, WorkflowMode,
    builtin_slash_commands, parse_command, render_harness,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tempfile::tempdir;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn render_to_string(state: &HarnessAppState, width: u16, height: u16) -> String {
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

#[test]
fn six_mode_axes_and_40_slash_commands_and_custom_toml_commands_work() {
    assert!(builtin_slash_commands().len() >= 40);

    let dir = tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".rago/commands")).unwrap();
    std::fs::write(
        dir.path().join(".rago/commands/audit_vn.toml"),
        "name = \"audit-vn\"\ndescription = \"Kiểm toán tuân thủ VN\"\nprompt = \"Kiểm tra tuân thủ cho {{args}}\"\n",
    )
    .unwrap();

    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // Axis 1: Shift+Tab cycles WorkflowMode (`Build -> Plan -> Review -> Ask`).
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Build
    );
    state.handle_key(key(KeyCode::BackTab));
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Plan
    );
    assert!(state.effective_policy().is_read_only);

    // Axis 2 & 3: `/permissions dont-ask` & `/sandbox read-only net=off`.
    state.execute_command(ParsedCommand::ApprovalPolicySet("dont-ask".to_string()));
    assert_eq!(
        state.loaded_settings.settings.modes.approval_policy,
        ApprovalPolicy::DontAsk
    );
    assert!(state.effective_policy().auto_deny_prompts);

    state.execute_command(ParsedCommand::SandboxSet {
        mode: "workspace-write".to_string(),
        network: Some(true),
    });
    assert_eq!(
        state.loaded_settings.settings.modes.sandbox_mode,
        SandboxMode::WorkspaceWrite
    );
    assert!(state.loaded_settings.settings.modes.network_access);

    // Axis 4 & 5: `/effort high` & `/output-style concise`.
    state.execute_command(ParsedCommand::Effort("high".to_string()));
    assert_eq!(
        state.loaded_settings.settings.model.reasoning_effort,
        ReasoningEffort::High
    );
    state.execute_command(ParsedCommand::OutputStyle("concise".to_string()));
    assert_eq!(
        state.loaded_settings.settings.model.output_style,
        OutputStyle::Concise
    );

    // Axis 6: `/vim` toggles Vim mode cleanly.
    state.execute_command(ParsedCommand::ToggleVim);
    assert_eq!(state.composer.keymap, EditorKeymap::Vim);
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.composer.vim_mode, VimMode::Normal);

    // Custom `.rago/commands/audit_vn.toml` expands template cleanly!
    let action = state.execute_command(ParsedCommand::Custom {
        name: "/audit-vn".to_string(),
        args: "rago-gov-vn".to_string(),
    });
    match action {
        HarnessAction::SubmitPrompt { prompt, .. } => {
            assert_eq!(prompt, "Kiểm tra tuân thủ cho rago-gov-vn");
        }
        other => panic!("expected SubmitPrompt, got {other:?}"),
    }
}

#[test]
fn config_modal_permissions_modal_debug_config_doctor_and_context_breakdown() {
    let dir = tempdir().unwrap();
    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // `/config set` updates provenance & effective values.
    state.execute_command(ParsedCommand::ConfigSet {
        key: "ui.theme".to_string(),
        value: "high-contrast".to_string(),
    });
    state.execute_command(ParsedCommand::DebugConfig);
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("runtime(/config)")
    );

    // `/doctor` emits health report without leaking secrets.
    state.execute_command(ParsedCommand::Doctor);
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("OS Sandbox Backend")
    );

    // `/context` prints detailed token breakdown.
    state.execute_command(ParsedCommand::Context);
    let ctx_msg = &state.messages.last().unwrap().text;
    assert!(ctx_msg.contains("Tool JSON schemas"));
    assert!(ctx_msg.contains("Free remaining"));

    // Interactive `/config` modal renders & cycles WorkflowMode on Space.
    state.execute_command(ParsedCommand::ConfigOpen);
    assert_eq!(state.active_modal, ActiveModal::Config);
    let cfg_frame = render_to_string(&state, 108, 28);
    assert!(cfg_frame.contains("Settings (/config"));
    state.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Plan
    );
    state.handle_key(key(KeyCode::Esc));

    // Interactive `/permissions` modal renders effective capabilities.
    state.execute_command(ParsedCommand::PermissionsOpen);
    assert_eq!(state.active_modal, ActiveModal::Permissions);
    let perm_frame = render_to_string(&state, 108, 26);
    assert!(perm_frame.contains("Permissions & Sandbox"));
    assert!(perm_frame.contains("Effective Allowed Capabilities"));
    state.handle_key(key(KeyCode::Esc));

    // Narrow responsive layout (72x22) renders cleanly.
    let narrow = render_to_string(&state, 72, 22);
    assert!(narrow.contains("Rago Harness"));
}

#[test]
fn line_range_mentions_btw_side_question_fork_and_esc_esc_rewind_rollback_files() {
    let dir = tempdir().unwrap();
    let sample = dir.path().join("app.rs");
    let content: Vec<String> = (1..=20).map(|i| format!("fn step_{i}() {{}}")).collect();
    std::fs::write(&sample, content.join("\n")).unwrap();

    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // Attach `@app.rs#L5-L8` via `/mention`.
    state.execute_command(ParsedCommand::Mention("@app.rs#L5-L8".to_string()));
    assert_eq!(state.composer.attached_files.len(), 1);
    assert_eq!(
        state.composer.attached_files[0].display_label(),
        "@app.rs#L5-L8"
    );

    // `/btw` emits ephemeral_btw = true without counting as main history.
    let before_hist = state.context_breakdown.history_tokens;
    let btw_act = state.execute_command(ParsedCommand::Btw("Rust edition là gì?".to_string()));
    assert!(matches!(
        btw_act,
        HarnessAction::SubmitPrompt {
            ephemeral_btw: true,
            ..
        }
    ));
    assert_eq!(state.context_breakdown.history_tokens, before_hist);

    // Submit a prompt referencing `@app.rs` (records checkpoint + file snapshot!).
    for ch in "Sửa @app.rs giúp tôi".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = state.handle_key(key(KeyCode::Enter));

    // Simulate a broken agent write on disk.
    std::fs::write(&sample, "CORRUPTED FILE").unwrap();

    // Double Escape (`Esc Esc`) opens Rewind modal; pressing Enter rolls back BOTH messages & app.rs!
    state.handle_key(key(KeyCode::Esc));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.active_modal, ActiveModal::Rewind);
    let rewind_screen = render_to_string(&state, 100, 24);
    assert!(rewind_screen.contains("Rewind Checkpoint"));

    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.active_modal, ActiveModal::None);
    let restored = std::fs::read_to_string(&sample).unwrap();
    assert!(restored.contains("fn step_1()"));
    assert!(!restored.contains("CORRUPTED"));
}

#[test]
fn mcp_todos_init_memory_and_inline_shell_dispatch() {
    let dir = tempdir().unwrap();
    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // `/init` creates AGENTS.md and `/memory` reads it.
    state.execute_command(ParsedCommand::Init);
    assert!(dir.path().join("AGENTS.md").exists());
    state.execute_command(ParsedCommand::Memory(None));
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Project Guidelines")
    );

    // `/mcp add` & `/mcp disable`
    state.execute_command(ParsedCommand::Mcp {
        subcmd: "add".to_string(),
        args: vec!["github".to_string(), "https://mcp.corp/gh".to_string()],
    });
    assert!(state.loaded_settings.settings.mcp_servers["github"].enabled);
    state.execute_command(ParsedCommand::Mcp {
        subcmd: "disable".to_string(),
        args: vec!["github".to_string()],
    });
    assert!(!state.loaded_settings.settings.mcp_servers["github"].enabled);

    // `/todos add` & `/todos done 1`
    state.execute_command(ParsedCommand::Todos {
        subcmd: Some("add".to_string()),
        rest: "Write M5 tests".to_string(),
    });
    state.execute_command(ParsedCommand::Todos {
        subcmd: Some("done".to_string()),
        rest: "1".to_string(),
    });
    assert!(state.todos[0].done);

    // `!git status` dispatches RunInlineShell
    let sh = state.execute_command(ParsedCommand::InlineShell("git status".to_string()));
    assert_eq!(sh, HarnessAction::RunInlineShell("git status".to_string()));
}

struct WriteStub {
    writes: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteStub {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_file".to_string(),
            description: "Write file".to_string(),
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
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("Wrote {}", args["path"])))
    }
}

#[tokio::test]
async fn hitl_modal_deny_with_feedback_end_to_end_with_real_agent_and_sqlite() {
    let dir = tempdir().unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(WriteStub {
        writes: Arc::clone(&writes),
    });

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
"#,
    )
    .unwrap();
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let sec = SecurityGuard::new(
        policy,
        AuditSink::new(
            Some(Arc::clone(&store) as Arc<dyn Storage>),
            Arc::new(NoOpAuditExporter),
        ),
    );

    let model = Arc::new(MockModel::new("mock", "coder"));
    model.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "w1".to_string(),
            name: "write_file".to_string(),
            arguments: json!({"path": "Cargo.toml"}),
        }],
        usage: TokenUsage {
            prompt_tokens: 25,
            completion_tokens: 15,
            total_tokens: 40,
        },
    });
    model.push_text("Đã nhận hướng dẫn: giữ nguyên Cargo.toml.");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: harness_hitl
name: "Harness HITL"
instructions: "Be careful."
model:
  provider: mock
  model_id: coder
guardian:
  enabled: false
"#,
    )
    .unwrap();
    let agent = Agent::new(spec, model.clone(), reg, HookRegistry::default())
        .with_security(sec)
        .with_storage(store);

    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    let mut stream = agent
        .run_stream(RunContext::new(), RunInput::new("Sửa cấu hình"))
        .await
        .unwrap();
    while let Some(evt) = stream.next().await {
        state.apply_run_event(&evt.unwrap());
    }
    assert!(state.approval_modal.is_some());

    // Operator presses `[E]`, enters guidance, presses Enter -> Agent resumes with guidance!
    state.handle_key(key(KeyCode::Char('e')));
    for ch in "Keep Cargo.toml untouched".chars() {
        state.handle_key(key(KeyCode::Char(ch)));
    }
    let act = state.handle_key(key(KeyCode::Enter));
    let (cp_id, decision, feedback) = match act {
        HarnessAction::Approve {
            checkpoint_id,
            decision,
            feedback,
        } => (checkpoint_id, decision, feedback),
        other => panic!("expected Approve, got {other:?}"),
    };
    assert_eq!(decision, ApprovalDecision::Deny);
    assert_eq!(feedback.as_deref(), Some("Keep Cargo.toml untouched"));

    let mut resumed = agent
        .resume_stream_with_feedback(RunContext::new(), &cp_id, decision, feedback)
        .await
        .unwrap();
    while let Some(evt) = resumed.next().await {
        state.apply_run_event(&evt.unwrap());
    }

    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let second_msgs = format!("{:?}", model.recorded_requests()[1].messages);
    assert!(second_msgs.contains("Keep Cargo.toml untouched"));
}

#[test]
fn setup_wizard_workspace_trust_and_project_init_modals_render_and_complete_end_to_end() {
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let loaded = LoadedSettings::load_from_env(dir.path()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // 1. `/setup` opens Provider Setup Wizard -> render Step 1 -> select Ollama -> Step 2 -> Complete!
    let parsed = parse_command("/setup", &state.custom_commands).unwrap();
    state.execute_command(parsed);
    assert_eq!(state.active_modal, ActiveModal::SetupWizard);

    let frame1 = render_to_string(&state, 110, 26);
    assert!(frame1.contains("Rago Provider Setup [1/2]"));
    assert!(frame1.contains("Ollama"));

    state.handle_key(key(KeyCode::Down)); // Ollama preset
    state.handle_key(key(KeyCode::Enter)); // Step 2: Configure
    let frame2 = render_to_string(&state, 110, 26);
    assert!(frame2.contains("Rago Provider Setup [2/2]"));
    assert!(frame2.contains("http://localhost:11434/v1"));

    let complete = state.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        complete,
        HarnessAction::CompleteSetup(ref done)
            if done.profile.provider == "openai-compat"
                && done.profile.base_url.as_deref() == Some("http://localhost:11434/v1")
    ));
    assert_eq!(state.active_modal, ActiveModal::None);

    // 2. Workspace Trust Gate: `[R]` enters Read-Only Safe Mode; `[Y]` trusts & persists!
    state.active_modal = ActiveModal::WorkspaceTrust;
    let trust_frame = render_to_string(&state, 110, 24);
    assert!(trust_frame.contains("Workspace Trust Gate"));

    let ro_action = state.handle_key(key(KeyCode::Char('r')));
    assert_eq!(ro_action, HarnessAction::TrustWorkspace { persist: false });
    assert_eq!(
        state.loaded_settings.settings.modes.sandbox_mode,
        SandboxMode::ReadOnly
    );

    state.active_modal = ActiveModal::WorkspaceTrust;
    let yes_action = state.handle_key(key(KeyCode::Char('y')));
    assert_eq!(yes_action, HarnessAction::TrustWorkspace { persist: true });
    assert_eq!(
        state.loaded_settings.settings.modes.sandbox_mode,
        SandboxMode::WorkspaceWrite
    );

    // 3. `/init --wizard` opens Project Init modal -> detects Rust -> scaffolds all 4 artifacts!
    let init_cmd = parse_command("/init --wizard", &state.custom_commands).unwrap();
    state.execute_command(init_cmd);
    assert_eq!(state.active_modal, ActiveModal::ProjectInit);

    let init_frame = render_to_string(&state, 110, 24);
    assert!(init_frame.contains("Rago Project Init"));
    assert!(init_frame.contains("Rust (Cargo)"));

    state.handle_key(key(KeyCode::Enter));
    assert_eq!(state.active_modal, ActiveModal::None);
    assert!(dir.path().join("AGENTS.md").exists());
    assert!(dir.path().join(".rago/config.toml").exists());
    assert!(dir.path().join(".rago/commands/quick-review.toml").exists());
    assert!(
        std::fs::read_to_string(dir.path().join(".gitignore"))
            .unwrap()
            .contains(".rago/config.local.toml")
    );
}
