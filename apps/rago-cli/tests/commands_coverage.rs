#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rago::{RunEvent, TokenUsage};
use rago_cli::{
    ActiveModal, ApprovalPolicy, EditorKeymap, FocusedPane, HarnessAction, HarnessAppState,
    LoadedSettings, LoadedSkillInfo, OutputStyle, ParsedCommand, ReasoningEffort, SandboxMode,
    ThemeKind, WorkflowMode, builtin_slash_commands, parse_command, render_harness,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tempfile::tempdir;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn dispatch_line(state: &mut HarnessAppState, line: &str) -> HarnessAction {
    let parsed = parse_command(line, &state.custom_commands)
        .unwrap_or_else(|| panic!("expected '{line}' to parse as a command"));
    state.execute_command(parsed)
}

fn render_text(state: &HarnessAppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let Ok(mut terminal) = Terminal::new(backend);
    let Ok(_) = terminal.draw(|f| render_harness(f, state));
    let buf = terminal.backend().buffer();
    let mut s = String::new();
    for y in 0..height {
        for x in 0..width {
            s.push_str(buf[(x, y)].symbol());
        }
        s.push('\n');
    }
    s
}

/// Meta-invariant test: EVERY command listed in `builtin_slash_commands()` MUST parse
/// into a real `ParsedCommand` (NEVER `ParsedCommand::Unknown`) and execute without panic!
#[test]
fn every_single_builtin_command_in_palette_parses_and_executes_without_unknown() {
    let dir = tempdir().unwrap();
    let builtins = builtin_slash_commands();
    assert!(
        builtins.len() >= 48,
        "expected >=48 built-in commands, found {}",
        builtins.len()
    );

    for def in &builtins {
        let parsed = parse_command(&def.name, &[])
            .unwrap_or_else(|| panic!("palette command '{}' failed to parse", def.name));
        assert!(
            !matches!(parsed, ParsedCommand::Unknown(_)),
            "palette command '{}' fell through to ParsedCommand::Unknown!",
            def.name
        );

        let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
        let mut state = HarnessAppState::new(dir.path(), loaded);
        let _ = state.execute_command(parsed);
    }
}

/// Group 1: `/new`, `/clear`, `/sessions`, `/resume`, `/fork`, `/rewind`, `/undo`, `/export`, `/quit`, `/exit`, `/q`.
#[test]
fn group1_session_branching_rewind_export_and_quit_commands() {
    let dir = tempdir().unwrap();
    let f = dir.path().join("note.txt");
    std::fs::write(&f, "v1").unwrap();

    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);
    let first_sid = state.sessions.active_id().to_string();

    // `/new feature-x` creates a distinct session and clears messages.
    state.push_user_message("msg in main", vec![]);
    dispatch_line(&mut state, "/new feature-x");
    let second_sid = state.sessions.active_id().to_string();
    assert_ne!(first_sid, second_sid);
    assert_eq!(state.messages.len(), 1); // only system notice

    // `/sessions` opens modal, Enter switches session cleanly.
    dispatch_line(&mut state, "/sessions");
    assert_eq!(state.active_modal, ActiveModal::Sessions);
    let screen = render_text(&state, 100, 24);
    assert!(screen.contains(&first_sid));
    assert!(screen.contains(&second_sid));
    state.handle_key(key(KeyCode::Esc));
    assert_eq!(state.active_modal, ActiveModal::None);

    // `/resume <prefix>` switches back to first session; unknown ID prints warning.
    dispatch_line(&mut state, &format!("/resume {}", &first_sid[..6]));
    assert_eq!(state.sessions.active_id(), first_sid);
    dispatch_line(&mut state, "/resume does_not_exist");
    assert!(state.messages.last().unwrap().text.contains("⚠"));

    // `/fork exp-branch` creates branched session.
    dispatch_line(&mut state, "/fork exp-branch");
    let forked_sid = state.sessions.active_id().to_string();
    assert_ne!(forked_sid, first_sid);

    // Record checkpoint -> mutate file -> `/undo` rolls back file cleanly!
    state
        .sessions
        .record_checkpoint(
            "edit note",
            state.messages.len(),
            dir.path(),
            &["note.txt".to_string()],
        )
        .unwrap();
    std::fs::write(&f, "broken").unwrap();
    dispatch_line(&mut state, "/undo");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");

    // `/rewind` with no remaining checkpoints reports clear warning instead of panicking.
    dispatch_line(&mut state, "/rewind");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Rewind failed")
    );

    // `/clear` wipes visible history.
    dispatch_line(&mut state, "/clear");
    assert_eq!(state.messages.len(), 1);

    // `/export custom.md` returns ExportTranscript action & export_markdown renders valid Markdown.
    let exp_act = dispatch_line(&mut state, "/export out.md");
    assert_eq!(
        exp_act,
        HarnessAction::ExportTranscript("out.md".to_string())
    );
    assert!(state.export_markdown().contains("# Rago Harness"));

    // `/quit`, `/exit`, `/q` all set `should_quit = true` and return `HarnessAction::Quit`.
    for alias in ["/quit", "/exit", "/q"] {
        state.should_quit = false;
        assert_eq!(dispatch_line(&mut state, alias), HarnessAction::Quit);
        assert!(state.should_quit);
    }
}

/// Group 2: `/context`, `/compact`, `/cost`, `/usage`, `/btw`, `/add-dir`, `/mention`.
#[test]
fn group2_context_token_optimization_and_file_mentions_commands() {
    let ws = tempdir().unwrap();
    let extra = tempdir().unwrap();
    std::fs::write(ws.path().join("a.rs"), "line1\nline2\nline3\nline4\n").unwrap();
    std::fs::write(extra.path().join("ext.rs"), "pub fn external() {}\n").unwrap();

    let loaded = LoadedSettings::load_layered(None, ws.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(ws.path(), loaded);

    // `/context` breakdown report.
    dispatch_line(&mut state, "/context");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("System instructions")
    );

    // `/compact focus on auth` reduces local message count & emits CompactContext action.
    for i in 0..10 {
        state.push_user_message(format!("message {i}"), vec![]);
    }
    let compact_act = dispatch_line(&mut state, "/compact focus on auth");
    assert_eq!(
        compact_act,
        HarnessAction::CompactContext(Some("focus on auth".to_string()))
    );
    assert!(state.messages.len() <= 9);

    // `/cost` & `/usage` reflect live token counters.
    state.apply_run_event(&RunEvent::UsageUpdated {
        usage: TokenUsage {
            prompt_tokens: 400,
            completion_tokens: 120,
            total_tokens: 520,
        },
        estimated_cost_usd: 0.0021,
    });
    dispatch_line(&mut state, "/cost");
    assert!(state.messages.last().unwrap().text.contains("520 tok"));
    dispatch_line(&mut state, "/usage");
    assert!(state.messages.last().unwrap().text.contains("$0.0021"));

    // `/btw` empty warns; `/btw question` emits ephemeral_btw = true.
    assert_eq!(dispatch_line(&mut state, "/btw"), HarnessAction::None);
    assert!(matches!(
        dispatch_line(&mut state, "/btw what is tokio?"),
        HarnessAction::SubmitPrompt {
            ephemeral_btw: true,
            ..
        }
    ));

    // `/add-dir` allows reading file from an explicitly added extra directory!
    let ext_file = extra.path().join("ext.rs");
    // Before `/add-dir`, reading outside workspace is denied!
    assert!(
        state
            .file_picker
            .read_jailed_mention(&ext_file.display().to_string())
            .is_err()
    );
    dispatch_line(&mut state, &format!("/add-dir {}", extra.path().display()));
    let (_, ext_content) = state
        .file_picker
        .read_jailed_mention(&ext_file.display().to_string())
        .unwrap();
    assert!(ext_content.contains("pub fn external"));

    // `/mention` attaches exact line slice `@a.rs#L2-L3`; empty `/mention` opens picker.
    dispatch_line(&mut state, "/mention @a.rs#L2-L3");
    assert_eq!(
        state.composer.attached_files[0].display_label(),
        "@a.rs#L2-L3"
    );
    dispatch_line(&mut state, "/mention");
    assert!(state.file_picker.open);
}

/// Group 3: `/model`, `/model <query>`, `/model add`, `/connect`, `/effort`, `/output-style`.
#[test]
fn group3_model_registry_connect_effort_and_output_style_commands() {
    let dir = tempdir().unwrap();
    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // `/model` opens picker modal; Down + Enter switches to gpt-5.
    dispatch_line(&mut state, "/model");
    assert!(state.model_modal.open);
    state.handle_key(key(KeyCode::Down));
    let sw = state.handle_key(key(KeyCode::Enter));
    assert!(matches!(sw, HarnessAction::SwitchModel(ref e) if e.model_id == "gpt-5"));

    // `/model add` registers vLLM endpoint and rejects raw `sk-` secret!
    let add_act = dispatch_line(
        &mut state,
        "/model add openai-compat llama-3.3-70b http://10.0.0.5:8000/v1 VLLM_KEY",
    );
    assert!(matches!(add_act, HarnessAction::SwitchModel(ref e) if e.model_id == "llama-3.3-70b"));

    let bad_secret = dispatch_line(
        &mut state,
        "/model add openai gpt-5 https://api.openai.com/v1 sk-raw-secret-key",
    );
    assert_eq!(bad_secret, HarnessAction::None);
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("never a raw secret")
    );

    // `/model <query>` switches by 1-based index or name.
    let by_idx = dispatch_line(&mut state, "/model 1");
    assert!(matches!(by_idx, HarnessAction::SwitchModel(ref e) if e.model_id == "gpt-5-mini"));

    // `/connect` checks env presence without echoing value.
    dispatch_line(&mut state, "/connect openai OPENAI_API_KEY");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("OPENAI_API_KEY")
    );

    // `/effort` valid + invalid.
    dispatch_line(&mut state, "/effort max");
    assert_eq!(
        state.loaded_settings.settings.model.reasoning_effort,
        ReasoningEffort::Max
    );
    dispatch_line(&mut state, "/effort ultra");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Usage: /effort")
    );

    // `/output-style` valid + invalid.
    dispatch_line(&mut state, "/output-style patch-only");
    assert_eq!(
        state.loaded_settings.settings.model.output_style,
        OutputStyle::PatchOnly
    );
    dispatch_line(&mut state, "/output-style unknown");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Usage: /output-style")
    );
}

/// Group 4 & 5: `/permissions`, `/approvals`, `/sandbox`, `/guardian`, `/config`, `/debug-config`,
/// `/doctor`, `/status`, `/statusline`, `/theme`, `/vim`, `/keymap`, `/details`.
#[test]
fn group4_and_5_security_config_diagnostics_and_ui_commands() {
    let dir = tempdir().unwrap();
    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);

    // `/permissions` modal + `R` reset cache.
    dispatch_line(&mut state, "/permissions");
    assert_eq!(state.active_modal, ActiveModal::Permissions);
    assert_eq!(
        state.handle_key(key(KeyCode::Char('r'))),
        HarnessAction::ResetPolicySession
    );
    assert_eq!(
        dispatch_line(&mut state, "/permissions reset"),
        HarnessAction::ResetPolicySession
    );

    // `/approvals` alias.
    dispatch_line(&mut state, "/approvals auto-edit");
    assert_eq!(
        state.loaded_settings.settings.modes.approval_policy,
        ApprovalPolicy::AutoEdit
    );

    // `/sandbox` mode + network flag.
    dispatch_line(&mut state, "/sandbox full-access net=on");
    assert_eq!(
        state.loaded_settings.settings.modes.sandbox_mode,
        SandboxMode::FullAccess
    );
    assert!(state.loaded_settings.settings.modes.network_access);

    // `/guardian off` & `/guardian on` & `/guardian status`.
    dispatch_line(&mut state, "/guardian off");
    assert!(!state.loaded_settings.settings.guardian.enabled);
    dispatch_line(&mut state, "/guardian on");
    assert!(state.loaded_settings.settings.guardian.enabled);
    dispatch_line(&mut state, "/guardian status");
    assert!(state.messages.last().unwrap().text.contains("enabled=true"));

    // `/config save` returns SaveLocalConfig; `/config set` valid & invalid.
    assert_eq!(
        dispatch_line(&mut state, "/config save"),
        HarnessAction::SaveLocalConfig
    );
    dispatch_line(&mut state, "/config set context.max_context_tokens 32000");
    assert_eq!(
        state.loaded_settings.settings.context.max_context_tokens,
        32_000
    );
    dispatch_line(&mut state, "/config set nope.key 123");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("unknown config key")
    );

    // `/debug-config`, `/doctor`, `/status`.
    dispatch_line(&mut state, "/debug-config");
    assert!(state.messages.last().unwrap().text.contains("32000"));
    dispatch_line(&mut state, "/doctor");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Guardian Streaming Defense")
    );
    dispatch_line(&mut state, "/status");
    assert!(state.messages.last().unwrap().text.contains("full-access"));

    // `/statusline off` hides status bar in rendered TestBackend frame; `on` restores it.
    dispatch_line(&mut state, "/statusline off");
    let no_bar = render_text(&state, 100, 24);
    assert!(!no_bar.contains("Ctx ["));
    dispatch_line(&mut state, "/statusline on");
    let with_bar = render_text(&state, 100, 24);
    assert!(with_bar.contains("Ctx ["));

    // `/theme`, `/vim`, `/keymap`, `/details`.
    dispatch_line(&mut state, "/theme light");
    assert_eq!(state.theme.kind, ThemeKind::Light);
    dispatch_line(&mut state, "/keymap vim");
    assert_eq!(state.composer.keymap, EditorKeymap::Vim);
    dispatch_line(&mut state, "/vim");
    assert_eq!(state.composer.keymap, EditorKeymap::Emacs);

    state.apply_run_event(&RunEvent::ToolCallRequested {
        call_id: "t1".to_string(),
        tool_name: "read_file".to_string(),
        args_redacted: json!({"path": "a.rs"}),
    });
    assert!(!state.tool_nodes[0].expanded);
    dispatch_line(&mut state, "/details");
    assert!(state.tool_nodes[0].expanded);
}

/// Group 6, 7, 8 & 9: `/plan`, `/mode`, `/diff`, `/review`, `/security-review`, `/todos`, `/init`,
/// `/memory`, `/agents`, `/tools`, `/collab`, `/mcp`, `/skills`, `/hooks`, `/ps`, `/editor`, `/help`,
/// `!shell`, and unknown commands.
#[test]
fn group6_7_8_9_workflow_ecosystem_shell_and_help_commands() {
    let dir = tempdir().unwrap();
    let loaded = LoadedSettings::load_layered(None, dir.path(), &BTreeMap::new()).unwrap();
    let mut state = HarnessAppState::new(dir.path(), loaded);
    state.loaded_skills.push(LoadedSkillInfo {
        name: "rust-async".to_string(),
        namespace: "core".to_string(),
        blake3_short: "abc123".to_string(),
    });

    // `/plan` without goal switches mode; `/plan <goal>` submits planning prompt in PLAN mode!
    dispatch_line(&mut state, "/plan");
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Plan
    );
    assert!(matches!(
        dispatch_line(&mut state, "/plan Design auth module"),
        HarnessAction::SubmitPrompt { ref prompt, .. } if prompt.contains("Design auth module")
    ));

    // `/mode`
    dispatch_line(&mut state, "/mode ask");
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Ask
    );
    dispatch_line(&mut state, "/mode build");
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Build
    );

    // `/diff` toggles fullscreen diff viewer.
    dispatch_line(&mut state, "/diff");
    assert!(state.diff_fullscreen);
    assert_eq!(state.focus, FocusedPane::DiffViewer);
    state.handle_key(key(KeyCode::Esc));
    assert!(!state.diff_fullscreen);

    // `/review` & `/security-review` switch to Review mode and emit audit prompt!
    assert!(matches!(
        dispatch_line(&mut state, "/review"),
        HarnessAction::SubmitPrompt { .. }
    ));
    assert_eq!(
        state.loaded_settings.settings.modes.workflow_mode,
        WorkflowMode::Review
    );
    assert!(matches!(
        dispatch_line(&mut state, "/security-review"),
        HarnessAction::SubmitPrompt { ref prompt, .. }
            if prompt.contains("security audit") && prompt.contains("PII/secret")
    ));

    // `/todos` full lifecycle: list empty -> add -> list -> done -> clear.
    dispatch_line(&mut state, "/todos");
    dispatch_line(&mut state, "/todos add Ship M5");
    dispatch_line(&mut state, "/todos done 1");
    assert!(state.todos[0].done);
    dispatch_line(&mut state, "/todos clear");
    assert!(state.todos.is_empty());

    // `/init` & `/memory`
    dispatch_line(&mut state, "/init");
    assert!(dir.path().join("AGENTS.md").exists());
    dispatch_line(&mut state, "/init"); // idempotent second call
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("already exists")
    );
    dispatch_line(&mut state, "/memory reload");
    assert!(state.messages.last().unwrap().text.contains("reload"));

    // `/agents`, `/tools`, `/collab`
    dispatch_line(&mut state, "/agents");
    assert_eq!(state.focus, FocusedPane::Inspector);
    dispatch_line(&mut state, "/tools");
    assert_eq!(state.focus, FocusedPane::Inspector);
    dispatch_line(&mut state, "/collab on");
    assert!(state.status.collab_enabled);
    dispatch_line(&mut state, "/collab off");
    assert!(!state.status.collab_enabled);

    // `/mcp` list/add/disable/enable/reload
    dispatch_line(&mut state, "/mcp list");
    dispatch_line(&mut state, "/mcp add db npx @mcp/postgres");
    dispatch_line(&mut state, "/mcp disable db");
    assert!(!state.loaded_settings.settings.mcp_servers["db"].enabled);
    dispatch_line(&mut state, "/mcp enable db");
    assert!(state.loaded_settings.settings.mcp_servers["db"].enabled);
    dispatch_line(&mut state, "/mcp reload");
    assert!(state.messages.last().unwrap().text.contains("Reloaded 1"));

    // `/skills` list & reload; `/hooks`
    dispatch_line(&mut state, "/skills list");
    assert!(state.messages.last().unwrap().text.contains("rust-async"));
    dispatch_line(&mut state, "/skills reload");
    assert!(state.messages.last().unwrap().text.contains("Reloaded 1"));
    dispatch_line(&mut state, "/hooks");
    assert!(state.messages.last().unwrap().text.contains("PreToolUse"));

    // `/ps`, `/editor`, `!shell`, `/help`, `/help security`, unknown command
    dispatch_line(&mut state, "/ps");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Background Jobs")
    );
    dispatch_line(&mut state, "/ps kill j9");
    assert_eq!(
        dispatch_line(&mut state, "/editor"),
        HarnessAction::OpenExternalEditor
    );
    assert_eq!(
        dispatch_line(&mut state, "!cargo --version"),
        HarnessAction::RunInlineShell("cargo --version".to_string())
    );
    dispatch_line(&mut state, "/help");
    assert!(state.messages.last().unwrap().text.contains("/rewind"));
    dispatch_line(&mut state, "/help security");
    assert!(state.messages.last().unwrap().text.contains("/guardian"));
    dispatch_line(&mut state, "/totally-unknown-cmd");
    assert!(
        state
            .messages
            .last()
            .unwrap()
            .text
            .contains("Unknown command")
    );
}
