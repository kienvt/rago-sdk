use std::collections::BTreeMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rago::{ApprovalDecision, RunEvent, TaintLevel, TokenUsage, ToolCapability};

use crate::commands::{
    ParsedCommand, SlashCommandDef, SlashCommandPalette, load_custom_commands, parse_command,
};
use crate::composer::{ComposerKeyOutcome, InputComposer};
use crate::diff::{UnifiedDiff, count_diff_deltas};
use crate::doctor::{format_diagnostics, run_diagnostics};
use crate::mentions::{AttachedFile, WorkspaceFilePicker};
use crate::models::{ModelCatalog, ModelPickerModal, ModelProfileEntry};
use crate::modes::{
    ApprovalPolicy, EditorKeymap, EffectiveRuntimePolicy, OutputStyle, ReasoningEffort,
    SandboxMode, WorkflowMode,
};
use crate::onboarding::{
    InitKeyOutcome, InitWizardState, SetupCompletion, SetupKeyOutcome, SetupWizardState,
};
use crate::sessions::SessionManager;
use crate::settings::{LoadedSettings, McpServerEntry};
use crate::theme::{ThemeKind, TuiTheme};

pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusedPane {
    #[default]
    Input,
    Conversation,
    Inspector,
    DiffViewer,
}

impl FocusedPane {
    pub fn next(self) -> Self {
        match self {
            Self::Input => Self::Inspector,
            Self::Inspector => Self::Conversation,
            Self::Conversation => Self::DiffViewer,
            Self::DiffViewer => Self::Input,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
    SideNote,
}

#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub role: ChatRole,
    pub text: String,
    pub attached_files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolNodeStatus {
    Running,
    Succeeded,
    Failed,
    AwaitingApproval,
}

#[derive(Debug, Clone)]
pub struct ToolCallNode {
    pub call_id: String,
    pub tool_name: String,
    pub agent_id: String,
    pub args_preview: String,
    pub status: ToolNodeStatus,
    pub duration_ms: Option<u64>,
    pub expanded: bool,
}

#[derive(Debug, Clone)]
pub struct SubAgentNode {
    pub agent_id: String,
    pub running: bool,
    pub tool_count: usize,
    pub completed_runs: usize,
    pub last_status: String,
}

#[derive(Debug, Clone)]
pub struct LoadedSkillInfo {
    pub name: String,
    pub namespace: String,
    pub blake3_short: String,
}

#[derive(Debug, Clone)]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

#[derive(Debug, Clone)]
pub struct ApprovalModalState {
    pub checkpoint_id: String,
    pub tool_name: String,
    pub capability: ToolCapability,
    pub summary: String,
    pub diff_preview: Option<String>,
    pub taint_warning: Option<String>,
    pub diff_scroll: u16,
    pub feedback_input: Option<String>,
}

/// Interactive overlay modal active in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveModal {
    None,
    Config,
    Permissions,
    Sessions,
    Rewind,
    SetupWizard,
    WorkspaceTrust,
    ProjectInit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GaugeLevel {
    Normal,
    Warn,
    Critical,
}

/// Detailed token breakdown for `/context` and bottom status bar gauge.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextBreakdown {
    pub system_tokens: usize,
    pub tool_schema_tokens: usize,
    pub attached_file_tokens: usize,
    pub history_tokens: usize,
    pub max_tokens: usize,
}

impl ContextBreakdown {
    pub fn total_used(&self) -> usize {
        self.system_tokens
            + self.tool_schema_tokens
            + self.attached_file_tokens
            + self.history_tokens
    }

    pub fn percent(&self) -> u16 {
        if self.max_tokens == 0 {
            return 0;
        }
        let pct = self
            .total_used()
            .saturating_mul(100)
            .checked_div(self.max_tokens)
            .unwrap_or(0)
            .min(100);
        u16::try_from(pct).unwrap_or(100)
    }

    pub fn level(&self) -> GaugeLevel {
        let p = self.percent();
        if p >= 85 {
            GaugeLevel::Critical
        } else if p >= 70 {
            GaugeLevel::Warn
        } else {
            GaugeLevel::Normal
        }
    }

    pub fn render_bar(&self, width: usize) -> String {
        let pct = usize::from(self.percent());
        let filled = (pct.saturating_mul(width)) / 100;
        let empty = width.saturating_sub(filled);
        format!("[{}{}]", "█".repeat(filled), "░".repeat(empty))
    }

    pub fn format_report(&self) -> String {
        let free = self.max_tokens.saturating_sub(self.total_used());
        format!(
            "=== Context Window Breakdown (/context) ===\n  Total: {} {}% ({}/{})\n  • System instructions : {:>6} tok\n  • Tool JSON schemas   : {:>6} tok\n  • Attached @files     : {:>6} tok\n  • Conversation history: {:>6} tok\n  • Free remaining      : {:>6} tok",
            self.render_bar(16),
            self.percent(),
            self.total_used(),
            self.max_tokens,
            self.system_tokens,
            self.tool_schema_tokens,
            self.attached_file_tokens,
            self.history_tokens,
            free
        )
    }
}

#[derive(Debug, Clone)]
pub struct TuiStatusBar {
    pub sandbox_backend: String,
    pub model_label: String,
    pub usage: TokenUsage,
    pub estimated_cost_usd: f64,
    pub guardian_interventions: usize,
    pub taint: TaintLevel,
    pub running: bool,
    pub collab_enabled: bool,
}

impl Default for TuiStatusBar {
    fn default() -> Self {
        Self {
            sandbox_backend: "Direct".to_string(),
            model_label: "openai:gpt-5-mini".to_string(),
            usage: TokenUsage::default(),
            estimated_cost_usd: 0.0,
            guardian_interventions: 0,
            taint: TaintLevel::Trusted,
            running: false,
            collab_enabled: false,
        }
    }
}

/// Side-effect actions dispatched asynchronously by `HarnessRunner`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessAction {
    None,
    SubmitPrompt {
        prompt: String,
        attached_files: Vec<AttachedFile>,
        ephemeral_btw: bool,
    },
    RunInlineShell(String),
    Approve {
        checkpoint_id: String,
        decision: ApprovalDecision,
        feedback: Option<String>,
    },
    SwitchModel(ModelProfileEntry),
    CompactContext(Option<String>),
    ResetPolicySession,
    ExportTranscript(String),
    OpenExternalEditor,
    SaveLocalConfig,
    TestSetupConnection,
    CompleteSetup(SetupCompletion),
    TrustWorkspace {
        persist: bool,
    },
    CancelRun,
    Quit,
}

/// Complete pure-Rust TEA Model for the standalone `apps/rago-cli` Agent Harness.
pub struct HarnessAppState {
    pub title: String,
    pub workspace_root: PathBuf,
    pub loaded_settings: LoadedSettings,
    pub theme: TuiTheme,
    pub focus: FocusedPane,
    pub diff_fullscreen: bool,
    pub active_modal: ActiveModal,
    pub modal_selected: usize,
    pub messages: Vec<ChatEntry>,
    pub streaming_buffer: String,
    pub tool_nodes: Vec<ToolCallNode>,
    pub inspector_selected: usize,
    pub sub_agents: BTreeMap<String, SubAgentNode>,
    pub loaded_skills: Vec<LoadedSkillInfo>,
    pub todos: Vec<TodoItem>,
    pub active_diff: Option<UnifiedDiff>,
    pub diff_scroll: u16,
    pub conversation_scroll: u16,
    pub approval_modal: Option<ApprovalModalState>,
    pub model_catalog: ModelCatalog,
    pub model_modal: ModelPickerModal,
    pub setup_wizard: SetupWizardState,
    pub init_wizard: InitWizardState,
    pub custom_commands: Vec<SlashCommandDef>,
    pub slash_palette: SlashCommandPalette,
    pub file_picker: WorkspaceFilePicker,
    pub composer: InputComposer,
    pub sessions: SessionManager,
    pub context_breakdown: ContextBreakdown,
    pub status: TuiStatusBar,
    pub spinner_tick: usize,
    pub should_quit: bool,
}

impl HarnessAppState {
    pub fn new(workspace_root: impl Into<PathBuf>, loaded_settings: LoadedSettings) -> Self {
        let root = workspace_root.into();
        let mut model_catalog = ModelCatalog::with_defaults();
        for prof in &loaded_settings.settings.model.profiles {
            let _ = model_catalog.register_profile(prof.clone());
        }
        let configured_key = format!(
            "{}:{}",
            loaded_settings.settings.model.provider, loaded_settings.settings.model.model_id
        );
        if model_catalog.select_by_query(&configured_key).is_err() {
            let _ = model_catalog.register_profile(ModelProfileEntry::new(
                &loaded_settings.settings.model.provider,
                &loaded_settings.settings.model.model_id,
                "Configured",
            ));
            let _ = model_catalog.select_by_query(&configured_key);
        }

        let theme = TuiTheme::from_kind(loaded_settings.settings.ui.theme);
        let mut composer = InputComposer::new();
        composer.set_keymap(loaded_settings.settings.ui.editor_keymap);

        let mut file_picker = WorkspaceFilePicker::new(&root);
        for extra in &loaded_settings.settings.context.extra_allowed_dirs {
            let _ = file_picker.add_allowed_dir(extra);
        }

        let custom_commands = load_custom_commands(&root);
        let slash_palette = SlashCommandPalette::new(custom_commands.clone());

        let status = TuiStatusBar {
            model_label: configured_key,
            sandbox_backend: rago::default_os_sandbox().backend_name().to_string(),
            ..TuiStatusBar::default()
        };

        let context_breakdown = ContextBreakdown {
            system_tokens: 180,
            tool_schema_tokens: 420,
            attached_file_tokens: 0,
            history_tokens: 0,
            max_tokens: loaded_settings.settings.context.max_context_tokens,
        };

        let init_wizard = InitWizardState::for_workspace(&root);

        Self {
            title: "Rago Harness".to_string(),
            workspace_root: root,
            loaded_settings,
            theme,
            focus: FocusedPane::Input,
            diff_fullscreen: false,
            active_modal: ActiveModal::None,
            modal_selected: 0,
            messages: Vec::new(),
            streaming_buffer: String::new(),
            tool_nodes: Vec::new(),
            inspector_selected: 0,
            sub_agents: BTreeMap::new(),
            loaded_skills: Vec::new(),
            todos: Vec::new(),
            active_diff: None,
            diff_scroll: 0,
            conversation_scroll: 0,
            approval_modal: None,
            model_catalog,
            model_modal: ModelPickerModal::default(),
            setup_wizard: SetupWizardState::new(),
            init_wizard,
            custom_commands,
            slash_palette,
            file_picker,
            composer,
            sessions: SessionManager::new("main"),
            context_breakdown,
            status,
            spinner_tick: 0,
            should_quit: false,
        }
    }

    pub fn effective_policy(&self) -> EffectiveRuntimePolicy {
        let m = &self.loaded_settings.settings.modes;
        EffectiveRuntimePolicy::compute(
            m.workflow_mode,
            m.approval_policy,
            m.sandbox_mode,
            m.network_access,
        )
    }

    pub fn push_system_note(&mut self, text: impl Into<String>) {
        self.messages.push(ChatEntry {
            role: ChatRole::System,
            text: text.into(),
            attached_files: Vec::new(),
        });
        self.recompute_context();
    }

    pub fn push_user_message(&mut self, text: impl Into<String>, attached_files: Vec<String>) {
        self.messages.push(ChatEntry {
            role: ChatRole::User,
            text: text.into(),
            attached_files,
        });
        self.recompute_context();
    }

    pub fn set_diff_preview(&mut self, diff: UnifiedDiff) {
        self.active_diff = Some(diff);
        self.diff_scroll = 0;
    }

    pub fn tick(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
    }

    pub fn spinner_glyph(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()]
    }

    pub fn recompute_context(&mut self) {
        let history_chars: usize = self
            .messages
            .iter()
            .filter(|m| m.role != ChatRole::SideNote)
            .map(|m| m.text.chars().count() + 12)
            .sum::<usize>()
            + self.streaming_buffer.chars().count();
        self.context_breakdown.history_tokens = history_chars.div_ceil(3);
        self.context_breakdown.attached_file_tokens = self
            .composer
            .attached_files
            .iter()
            .map(|f| f.estimated_tokens)
            .sum();
        self.context_breakdown.max_tokens =
            self.loaded_settings.settings.context.max_context_tokens;
    }

    pub fn compact_local_history(&mut self) -> (usize, usize) {
        self.recompute_context();
        let before = self.context_breakdown.total_used();
        if self.messages.len() > 7 {
            let drop_end = self.messages.len().saturating_sub(6);
            let dropped = drop_end.saturating_sub(1);
            let notice = ChatEntry {
                role: ChatRole::System,
                text: format!(
                    "[Context compacted: {dropped} earlier messages summarized to save prompt tokens.]"
                ),
                attached_files: Vec::new(),
            };
            self.messages.splice(1..drop_end, std::iter::once(notice));
        }
        self.recompute_context();
        (before, self.context_breakdown.total_used())
    }

    pub fn export_markdown(&self) -> String {
        let m = &self.loaded_settings.settings.modes;
        let mut out = format!(
            "# {} — Session `{}`\n\n- Model: `{}` (effort: `{}`)\n- Modes: `{}` / `{}` / `{}`\n- Tokens: {}\n\n---\n\n",
            self.title,
            self.sessions.active_id(),
            self.status.model_label,
            self.loaded_settings.settings.model.reasoning_effort.label(),
            m.workflow_mode.label(),
            m.approval_policy.label(),
            m.sandbox_mode.label(),
            self.status.usage.total_tokens,
        );
        for msg in &self.messages {
            let label = match msg.role {
                ChatRole::User => "### You",
                ChatRole::Assistant => "### Rago",
                ChatRole::System => "### System",
                ChatRole::SideNote => "### Side-Question (/btw)",
            };
            out.push_str(label);
            out.push('\n');
            if !msg.attached_files.is_empty() {
                out.push_str(&format!(
                    "_Attached: {}_\n\n",
                    msg.attached_files.join(", ")
                ));
            }
            out.push_str(&msg.text);
            out.push_str("\n\n");
        }
        out
    }

    pub fn apply_run_event(&mut self, evt: &RunEvent) {
        self.apply_run_event_inner(evt, None);
    }

    fn apply_run_event_inner(&mut self, evt: &RunEvent, sub_agent_id: Option<&str>) {
        match evt {
            RunEvent::RunStarted { agent_id, .. } => {
                if let Some(child_id) = sub_agent_id {
                    let entry = self
                        .sub_agents
                        .entry(child_id.to_string())
                        .or_insert_with(|| SubAgentNode {
                            agent_id: child_id.to_string(),
                            running: true,
                            tool_count: 0,
                            completed_runs: 0,
                            last_status: "running".to_string(),
                        });
                    entry.running = true;
                    entry.last_status = "running".to_string();
                } else {
                    self.status.running = true;
                    if self.title == "Rago Harness" && !agent_id.is_empty() {
                        self.title = format!("Rago — {agent_id}");
                    }
                }
            }
            RunEvent::ThinkingDelta { text } => {
                if sub_agent_id.is_none() && !text.is_empty() {
                    self.status.running = true;
                }
            }
            RunEvent::TextDelta { text } => {
                if sub_agent_id.is_none() {
                    self.streaming_buffer.push_str(text);
                    self.recompute_context();
                }
            }
            RunEvent::ToolProgress {
                call_id, message, ..
            } => {
                if let Some(node) = self.tool_nodes.iter_mut().find(|n| n.call_id == *call_id) {
                    node.args_preview = message.clone();
                }
            }
            RunEvent::ToolCallRequested {
                call_id,
                tool_name,
                args_redacted,
            } => {
                let owner = sub_agent_id.unwrap_or("main").to_string();
                if let Some(child) = sub_agent_id
                    && let Some(sa) = self.sub_agents.get_mut(child)
                {
                    sa.tool_count += 1;
                }
                let args_preview = serde_json::to_string(args_redacted).unwrap_or_default();
                let show_details = self.loaded_settings.settings.ui.show_tool_details;
                self.tool_nodes.push(ToolCallNode {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    agent_id: owner,
                    args_preview,
                    status: ToolNodeStatus::Running,
                    duration_ms: None,
                    expanded: show_details,
                });
            }
            RunEvent::ToolCallCompleted {
                call_id,
                is_error,
                duration_ms,
                ..
            } => {
                if let Some(node) = self.tool_nodes.iter_mut().find(|n| n.call_id == *call_id) {
                    node.status = if *is_error {
                        ToolNodeStatus::Failed
                    } else {
                        ToolNodeStatus::Succeeded
                    };
                    node.duration_ms = Some(*duration_ms);
                }
            }
            RunEvent::ApprovalRequired {
                checkpoint_id,
                tool_name,
                capability,
                summary,
                diff_preview,
            } => {
                if let Some(last) = self
                    .tool_nodes
                    .iter_mut()
                    .rev()
                    .find(|n| n.tool_name == *tool_name && n.status == ToolNodeStatus::Running)
                {
                    last.status = ToolNodeStatus::AwaitingApproval;
                }
                if let Some(raw_diff) = diff_preview {
                    let (added, removed) = count_diff_deltas(raw_diff);
                    self.active_diff = Some(UnifiedDiff {
                        file_path: summary.clone(),
                        added,
                        removed,
                        raw_diff: raw_diff.clone(),
                    });
                }
                let taint_warning = if self.status.taint >= TaintLevel::Untrusted {
                    Some("Untrusted external/MCP taint active — escalated to HITL".to_string())
                } else {
                    None
                };
                self.approval_modal = Some(ApprovalModalState {
                    checkpoint_id: checkpoint_id.clone(),
                    tool_name: tool_name.clone(),
                    capability: *capability,
                    summary: summary.clone(),
                    diff_preview: diff_preview.clone(),
                    taint_warning,
                    diff_scroll: 0,
                    feedback_input: None,
                });
                self.status.running = false;
            }
            RunEvent::SubAgentEvent {
                child_agent_id,
                event,
                ..
            } => {
                self.sub_agents
                    .entry(child_agent_id.clone())
                    .or_insert_with(|| SubAgentNode {
                        agent_id: child_agent_id.clone(),
                        running: true,
                        tool_count: 0,
                        completed_runs: 0,
                        last_status: "active".to_string(),
                    });
                self.apply_run_event_inner(event, Some(child_agent_id));
            }
            RunEvent::GuardianIntervention {
                kind,
                action,
                reason_code,
            } => {
                self.status.guardian_interventions += 1;
                self.push_system_note(format!("🛡️ Guardian [{kind}/{action}]: {reason_code}"));
            }
            RunEvent::UsageUpdated {
                usage,
                estimated_cost_usd,
            } => {
                self.status.usage.add_assign(*usage);
                self.status.estimated_cost_usd += *estimated_cost_usd;
            }
            RunEvent::RunPaused { checkpoint_id } => {
                self.status.running = false;
                if self.approval_modal.is_none() {
                    self.push_system_note(format!("Run paused at checkpoint {checkpoint_id}"));
                }
            }
            RunEvent::RunCompleted { output } => {
                if let Some(child_id) = sub_agent_id {
                    if let Some(sa) = self.sub_agents.get_mut(child_id) {
                        sa.running = false;
                        sa.completed_runs += 1;
                        sa.last_status = "done".to_string();
                    }
                } else {
                    let final_text = if !self.streaming_buffer.is_empty() {
                        std::mem::take(&mut self.streaming_buffer)
                    } else {
                        output.text.clone()
                    };
                    if !final_text.is_empty() {
                        self.messages.push(ChatEntry {
                            role: ChatRole::Assistant,
                            text: final_text,
                            attached_files: Vec::new(),
                        });
                    }
                    self.status.usage = output.usage;
                    self.status.running = false;
                    self.recompute_context();
                }
            }
            RunEvent::RunFailed {
                error_code,
                safe_message,
            } => {
                if let Some(child_id) = sub_agent_id {
                    if let Some(sa) = self.sub_agents.get_mut(child_id) {
                        sa.running = false;
                        sa.last_status = format!("err:{error_code}");
                    }
                } else {
                    self.streaming_buffer.clear();
                    self.status.running = false;
                    self.push_system_note(format!("⚠ Run failed ({error_code}): {safe_message}"));
                }
            }
        }
    }

    pub fn handle_mouse_scroll(&mut self, delta: i16) {
        if let Some(modal) = &mut self.approval_modal {
            if delta < 0 {
                modal.diff_scroll = modal.diff_scroll.saturating_sub(delta.unsigned_abs());
            } else {
                modal.diff_scroll = modal.diff_scroll.saturating_add(delta.unsigned_abs());
            }
            return;
        }
        if self.focus == FocusedPane::DiffViewer || self.diff_fullscreen {
            if delta < 0 {
                self.diff_scroll = self.diff_scroll.saturating_sub(delta.unsigned_abs());
            } else {
                self.diff_scroll = self.diff_scroll.saturating_add(delta.unsigned_abs());
            }
        } else if delta < 0 {
            self.conversation_scroll = self
                .conversation_scroll
                .saturating_sub(delta.unsigned_abs());
        } else {
            self.conversation_scroll = self
                .conversation_scroll
                .saturating_add(delta.unsigned_abs());
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> HarnessAction {
        if self.approval_modal.is_some() {
            return self.handle_approval_modal_key(key);
        }
        if self.model_modal.open {
            return self.handle_model_modal_key(key);
        }
        if self.active_modal != ActiveModal::None {
            return self.handle_active_modal_key(key);
        }

        // Ctrl+C cancels active run or exits cleanly.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.status.running {
                self.status.running = false;
                self.push_system_note("Cancellation requested (^C).");
                return HarnessAction::CancelRun;
            }
            self.should_quit = true;
            return HarnessAction::Quit;
        }

        // Shift+Tab cycles WorkflowMode (`Build -> Plan -> Review -> Ask`).
        if key.code == KeyCode::BackTab {
            let next = self.loaded_settings.settings.modes.workflow_mode.cycle();
            self.loaded_settings.settings.modes.workflow_mode = next;
            self.push_system_note(format!(
                "Workflow mode switched to [{}] ({}).",
                next.label(),
                if next.is_read_only() {
                    "read-only enforced"
                } else {
                    "write-capable per sandbox"
                }
            ));
            return HarnessAction::None;
        }

        // Slash Command Palette navigation.
        if self.slash_palette.open {
            match key.code {
                KeyCode::Up => {
                    self.slash_palette.move_up();
                    return HarnessAction::None;
                }
                KeyCode::Down => {
                    self.slash_palette.move_down();
                    return HarnessAction::None;
                }
                KeyCode::Tab => {
                    if let Some(cmd) = self.slash_palette.selected_command().cloned() {
                        self.composer.set_text(format!("{} ", cmd.name));
                        self.slash_palette.close();
                    }
                    return HarnessAction::None;
                }
                KeyCode::Esc => {
                    self.slash_palette.close();
                    return HarnessAction::None;
                }
                KeyCode::Enter => {
                    if let Some(cmd) = self.slash_palette.selected_command().cloned() {
                        self.composer.set_text(cmd.name);
                        self.slash_palette.close();
                        let (submitted, _) = self.composer.take_submission();
                        if let Some(parsed) = parse_command(&submitted, &self.custom_commands) {
                            return self.execute_command(parsed);
                        }
                    }
                    return HarnessAction::None;
                }
                _ => {}
            }
        }

        // `@` File Mention Picker navigation.
        if self.file_picker.open {
            match key.code {
                KeyCode::Up => {
                    self.file_picker.move_up();
                    return HarnessAction::None;
                }
                KeyCode::Down => {
                    self.file_picker.move_down();
                    return HarnessAction::None;
                }
                KeyCode::Tab | KeyCode::Enter => {
                    if let Some(path) = self.file_picker.selected_path().map(ToString::to_string) {
                        let attached = self
                            .file_picker
                            .read_jailed_mention(&path)
                            .ok()
                            .map(|(m, _)| m);
                        self.composer.complete_at_mention(&path, attached);
                        self.file_picker.close();
                        self.recompute_context();
                    }
                    return HarnessAction::None;
                }
                KeyCode::Esc => {
                    self.file_picker.close();
                    return HarnessAction::None;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Tab {
            self.focus = self.focus.next();
            return HarnessAction::None;
        }

        if self.focus == FocusedPane::Inspector {
            match key.code {
                KeyCode::Up => {
                    self.inspector_selected = self.inspector_selected.saturating_sub(1);
                    return HarnessAction::None;
                }
                KeyCode::Down => {
                    if self.inspector_selected + 1 < self.tool_nodes.len() {
                        self.inspector_selected += 1;
                    }
                    return HarnessAction::None;
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    if let Some(node) = self.tool_nodes.get_mut(self.inspector_selected) {
                        node.expanded = !node.expanded;
                    }
                    return HarnessAction::None;
                }
                KeyCode::Esc => {
                    self.focus = FocusedPane::Input;
                    return HarnessAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::PageUp => {
                self.handle_mouse_scroll(-6);
                return HarnessAction::None;
            }
            KeyCode::PageDown => {
                self.handle_mouse_scroll(6);
                return HarnessAction::None;
            }
            KeyCode::Esc if self.diff_fullscreen => {
                self.diff_fullscreen = false;
                self.focus = FocusedPane::Input;
                return HarnessAction::None;
            }
            _ => {}
        }

        self.focus = FocusedPane::Input;
        match self.composer.handle_key(key) {
            ComposerKeyOutcome::DoubleEscapeRewind => {
                self.active_modal = ActiveModal::Rewind;
                self.modal_selected = 0;
                return HarnessAction::None;
            }
            ComposerKeyOutcome::Submit => {
                let (submitted, mut attached_files) = self.composer.take_submission();
                self.slash_palette.close();
                self.file_picker.close();
                if submitted.is_empty() {
                    return HarnessAction::None;
                }
                if let Some(parsed) = parse_command(&submitted, &self.custom_commands) {
                    return self.execute_command(parsed);
                }
                // Auto-resolve inline `@path#L10-L45` tokens typed directly without the picker!
                for token in submitted.split_whitespace() {
                    if token.starts_with('@')
                        && let Ok((meta, _)) = self.file_picker.read_jailed_mention(token)
                        && !attached_files
                            .iter()
                            .any(|f| f.display_label() == meta.display_label())
                    {
                        attached_files.push(meta);
                    }
                }
                let labels: Vec<String> = attached_files
                    .iter()
                    .map(AttachedFile::display_label)
                    .collect();
                let tracked_paths: Vec<String> = attached_files
                    .iter()
                    .map(|f| f.relative_path.clone())
                    .collect();
                if self.loaded_settings.settings.context.checkpointing_enabled {
                    let _ = self.sessions.record_checkpoint(
                        submitted.chars().take(48).collect::<String>(),
                        self.messages.len(),
                        &self.workspace_root,
                        &tracked_paths,
                    );
                }
                self.push_user_message(&submitted, labels);
                return HarnessAction::SubmitPrompt {
                    prompt: submitted,
                    attached_files,
                    ephemeral_btw: false,
                };
            }
            ComposerKeyOutcome::Handled => {}
        }

        self.sync_autocomplete_popups();
        HarnessAction::None
    }

    fn sync_autocomplete_popups(&mut self) {
        if let Some(slash_q) = self.composer.active_slash_query().map(ToString::to_string) {
            self.file_picker.close();
            self.slash_palette.update_query(&slash_q);
        } else {
            self.slash_palette.close();
            if let Some((_, at_q)) = self.composer.active_at_query() {
                self.file_picker.update_query(&at_q);
            } else {
                self.file_picker.close();
            }
        }
    }

    fn handle_approval_modal_key(&mut self, key: KeyEvent) -> HarnessAction {
        let Some(modal) = &mut self.approval_modal else {
            return HarnessAction::None;
        };
        if let Some(fb) = &mut modal.feedback_input {
            match key.code {
                KeyCode::Esc => modal.feedback_input = None,
                KeyCode::Backspace => {
                    fb.pop();
                }
                KeyCode::Enter => {
                    let feedback_text = fb.trim().to_string();
                    let cp = modal.checkpoint_id.clone();
                    self.approval_modal = None;
                    return HarnessAction::Approve {
                        checkpoint_id: cp,
                        decision: ApprovalDecision::Deny,
                        feedback: (!feedback_text.is_empty()).then_some(feedback_text),
                    };
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    fb.push(ch);
                }
                _ => {}
            }
            return HarnessAction::None;
        }
        match key.code {
            KeyCode::Up => {
                modal.diff_scroll = modal.diff_scroll.saturating_sub(1);
                HarnessAction::None
            }
            KeyCode::Down => {
                modal.diff_scroll = modal.diff_scroll.saturating_add(1);
                HarnessAction::None
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let cp = modal.checkpoint_id.clone();
                self.approval_modal = None;
                HarnessAction::Approve {
                    checkpoint_id: cp,
                    decision: ApprovalDecision::ApproveOnce,
                    feedback: None,
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                let cp = modal.checkpoint_id.clone();
                self.approval_modal = None;
                HarnessAction::Approve {
                    checkpoint_id: cp,
                    decision: ApprovalDecision::ApproveSession,
                    feedback: None,
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                let cp = modal.checkpoint_id.clone();
                self.approval_modal = None;
                HarnessAction::Approve {
                    checkpoint_id: cp,
                    decision: ApprovalDecision::Deny,
                    feedback: None,
                }
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                modal.feedback_input = Some(String::new());
                HarnessAction::None
            }
            _ => HarnessAction::None,
        }
    }

    fn handle_model_modal_key(&mut self, key: KeyEvent) -> HarnessAction {
        if let Some(input) = &mut self.model_modal.register_input {
            match key.code {
                KeyCode::Esc => {
                    self.model_modal.register_input = None;
                    self.model_modal.error_message = None;
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Enter => {
                    let raw = input.trim().to_string();
                    let parts: Vec<&str> = raw.split_whitespace().collect();
                    if parts.len() < 2 {
                        self.model_modal.error_message = Some(
                            "Format: <provider> <model_id> [base_url] [api_key_env]".to_string(),
                        );
                        return HarnessAction::None;
                    }
                    let mut entry = ModelProfileEntry::new(parts[0], parts[1], "Custom");
                    if let Some(url) = parts.get(2) {
                        entry = entry.with_base_url(*url);
                    }
                    if let Some(env) = parts.get(3) {
                        entry = entry.with_api_key_env(*env);
                    }
                    match self.model_catalog.register_profile(entry.clone()) {
                        Ok(idx) => {
                            let _ = self.model_catalog.select_by_index(idx);
                            self.loaded_settings.settings.model.provider = entry.provider.clone();
                            self.loaded_settings.settings.model.model_id = entry.model_id.clone();
                            self.status.model_label = entry.key();
                            self.model_modal.close();
                            self.push_system_note(format!(
                                "Registered & switched to `{}` ({}).",
                                entry.key(),
                                entry.display_endpoint()
                            ));
                            return HarnessAction::SwitchModel(entry);
                        }
                        Err(err) => self.model_modal.error_message = Some(err.to_string()),
                    }
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(ch);
                }
                _ => {}
            }
            return HarnessAction::None;
        }
        let count = self.model_catalog.entries().len();
        match key.code {
            KeyCode::Esc => {
                self.model_modal.close();
                HarnessAction::None
            }
            KeyCode::Up => {
                self.model_modal.move_up(count);
                HarnessAction::None
            }
            KeyCode::Down => {
                self.model_modal.move_down(count);
                HarnessAction::None
            }
            KeyCode::Char('+') | KeyCode::Char('a') => {
                self.model_modal.register_input = Some(String::new());
                self.model_modal.error_message = None;
                HarnessAction::None
            }
            KeyCode::Enter => {
                if let Ok(entry) = self
                    .model_catalog
                    .select_by_index(self.model_modal.selected)
                    .cloned()
                {
                    self.loaded_settings.settings.model.provider = entry.provider.clone();
                    self.loaded_settings.settings.model.model_id = entry.model_id.clone();
                    self.status.model_label = entry.key();
                    self.model_modal.close();
                    self.push_system_note(format!("Switched active model to `{}`.", entry.key()));
                    return HarnessAction::SwitchModel(entry);
                }
                self.model_modal.close();
                HarnessAction::None
            }
            _ => HarnessAction::None,
        }
    }

    fn handle_active_modal_key(&mut self, key: KeyEvent) -> HarnessAction {
        match self.active_modal {
            ActiveModal::SetupWizard => match self.setup_wizard.handle_key(key) {
                SetupKeyOutcome::Stay => return HarnessAction::None,
                SetupKeyOutcome::Cancelled => {
                    self.active_modal = ActiveModal::None;
                    return HarnessAction::None;
                }
                SetupKeyOutcome::SkipToMock => {
                    self.active_modal = ActiveModal::None;
                    self.push_system_note(
                            "Skipped Provider Setup — running in offline mode. Run `/setup` anytime to connect a real LLM.",
                        );
                    return HarnessAction::None;
                }
                SetupKeyOutcome::TestConnection => {
                    self.setup_wizard.status_message = Some("Testing connection...".to_string());
                    return HarnessAction::TestSetupConnection;
                }
                SetupKeyOutcome::Complete(done) => {
                    self.active_modal = ActiveModal::None;
                    return HarnessAction::CompleteSetup(done);
                }
            },
            ActiveModal::WorkspaceTrust => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.active_modal = ActiveModal::None;
                    self.loaded_settings.settings.modes.sandbox_mode = SandboxMode::WorkspaceWrite;
                    return HarnessAction::TrustWorkspace { persist: true };
                }
                KeyCode::Char('r') | KeyCode::Char('R') | KeyCode::Esc => {
                    self.active_modal = ActiveModal::None;
                    self.loaded_settings.settings.modes.sandbox_mode = SandboxMode::ReadOnly;
                    self.push_system_note(
                        "Opened workspace in Read-Only Safe Mode (no writes or shell execution).",
                    );
                    return HarnessAction::TrustWorkspace { persist: false };
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    self.active_modal = ActiveModal::None;
                    self.should_quit = true;
                    return HarnessAction::Quit;
                }
                _ => return HarnessAction::None,
            },
            ActiveModal::ProjectInit => match self.init_wizard.handle_key(key) {
                InitKeyOutcome::Stay => return HarnessAction::None,
                InitKeyOutcome::Cancelled => {
                    self.active_modal = ActiveModal::None;
                    return HarnessAction::None;
                }
                InitKeyOutcome::Execute => {
                    self.active_modal = ActiveModal::None;
                    match self.init_wizard.apply(&self.workspace_root) {
                        Ok(actions) => {
                            self.custom_commands = load_custom_commands(&self.workspace_root);
                            self.push_system_note(format!(
                                "Workspace Init ({}) completed:\n  • {}",
                                self.init_wizard.stack.label(),
                                actions.join("\n  • ")
                            ));
                        }
                        Err(err) => {
                            self.push_system_note(format!("⚠ Project init failed: {err}"));
                        }
                    }
                    return HarnessAction::None;
                }
            },
            _ => {}
        }

        match key.code {
            KeyCode::Esc => {
                self.active_modal = ActiveModal::None;
                return HarnessAction::None;
            }
            KeyCode::Up => {
                self.modal_selected = self.modal_selected.saturating_sub(1);
                return HarnessAction::None;
            }
            KeyCode::Down => {
                self.modal_selected += 1;
                return HarnessAction::None;
            }
            _ => {}
        }

        match self.active_modal {
            ActiveModal::Config => {
                const CONFIG_ROWS: usize = 9;
                self.modal_selected %= CONFIG_ROWS;
                match key.code {
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let s = &mut self.loaded_settings.settings;
                        match self.modal_selected {
                            0 => s.modes.workflow_mode = s.modes.workflow_mode.cycle(),
                            1 => s.modes.approval_policy = s.modes.approval_policy.cycle(),
                            2 => s.modes.sandbox_mode = s.modes.sandbox_mode.cycle(),
                            3 => s.modes.network_access = !s.modes.network_access,
                            4 => s.model.reasoning_effort = s.model.reasoning_effort.cycle(),
                            5 => s.model.output_style = s.model.output_style.cycle(),
                            6 => {
                                s.ui.theme = s.ui.theme.cycle();
                                self.theme = TuiTheme::from_kind(s.ui.theme);
                            }
                            7 => {
                                s.ui.editor_keymap = s.ui.editor_keymap.toggle();
                                self.composer.set_keymap(s.ui.editor_keymap);
                            }
                            8 => s.guardian.enabled = !s.guardian.enabled,
                            _ => {}
                        }
                    }
                    KeyCode::Char('s') | KeyCode::Char('S') => {
                        self.active_modal = ActiveModal::None;
                        return HarnessAction::SaveLocalConfig;
                    }
                    _ => {}
                }
            }
            ActiveModal::Permissions => {
                const PERM_ROWS: usize = 4;
                self.modal_selected %= PERM_ROWS;
                match key.code {
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let m = &mut self.loaded_settings.settings.modes;
                        match self.modal_selected {
                            0 => m.workflow_mode = m.workflow_mode.cycle(),
                            1 => m.approval_policy = m.approval_policy.cycle(),
                            2 => m.sandbox_mode = m.sandbox_mode.cycle(),
                            3 => m.network_access = !m.network_access,
                            _ => {}
                        }
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        self.active_modal = ActiveModal::None;
                        return HarnessAction::ResetPolicySession;
                    }
                    _ => {}
                }
            }
            ActiveModal::Sessions => {
                let ids: Vec<String> = self
                    .sessions
                    .list()
                    .into_iter()
                    .map(|s| s.session_id.clone())
                    .collect();
                if !ids.is_empty() {
                    self.modal_selected %= ids.len();
                    if key.code == KeyCode::Enter {
                        let target = ids[self.modal_selected].clone();
                        let _ = self.sessions.switch_to(&target);
                        self.active_modal = ActiveModal::None;
                        self.push_system_note(format!("Switched to session `{target}`."));
                    }
                }
            }
            ActiveModal::Rewind => {
                let cps: Vec<String> = self
                    .sessions
                    .active()
                    .map(|s| s.checkpoints.iter().map(|c| c.id.clone()).collect())
                    .unwrap_or_default();
                if !cps.is_empty() {
                    self.modal_selected %= cps.len();
                    if key.code == KeyCode::Enter {
                        let target_cp = cps[self.modal_selected].clone();
                        self.active_modal = ActiveModal::None;
                        return self.execute_command(ParsedCommand::Rewind(Some(target_cp)));
                    }
                }
            }
            ActiveModal::None
            | ActiveModal::SetupWizard
            | ActiveModal::WorkspaceTrust
            | ActiveModal::ProjectInit => {}
        }
        HarnessAction::None
    }

    pub fn execute_command(&mut self, cmd: ParsedCommand) -> HarnessAction {
        match cmd {
            ParsedCommand::InlineShell(shell_cmd) => {
                self.push_system_note(format!("! Executing in sandbox: `{shell_cmd}`"));
                HarnessAction::RunInlineShell(shell_cmd)
            }
            ParsedCommand::New(title) => {
                let sid = self
                    .sessions
                    .create_new(title.unwrap_or_else(|| "session".to_string()));
                self.messages.clear();
                self.streaming_buffer.clear();
                self.tool_nodes.clear();
                self.sub_agents.clear();
                self.active_diff = None;
                self.recompute_context();
                self.push_system_note(format!("Started fresh session `{sid}`."));
                HarnessAction::None
            }
            ParsedCommand::Clear => {
                self.messages.clear();
                self.streaming_buffer.clear();
                self.recompute_context();
                self.push_system_note("Visible conversation cleared.");
                HarnessAction::None
            }
            ParsedCommand::Sessions => {
                self.active_modal = ActiveModal::Sessions;
                self.modal_selected = 0;
                HarnessAction::None
            }
            ParsedCommand::Resume(maybe_id) => match maybe_id {
                Some(id) => match self.sessions.switch_to(&id) {
                    Ok(rec) => {
                        let sid = rec.session_id.clone();
                        self.push_system_note(format!("Resumed session `{sid}`."));
                        HarnessAction::None
                    }
                    Err(e) => {
                        self.push_system_note(format!("⚠ {e}"));
                        HarnessAction::None
                    }
                },
                None => {
                    self.active_modal = ActiveModal::Sessions;
                    self.modal_selected = 0;
                    HarnessAction::None
                }
            },
            ParsedCommand::Fork(name) => match self.sessions.fork_active(name) {
                Ok(new_id) => {
                    self.push_system_note(format!("Forked active session into branch `{new_id}`."));
                    HarnessAction::None
                }
                Err(e) => {
                    self.push_system_note(format!("⚠ {e}"));
                    HarnessAction::None
                }
            },
            ParsedCommand::Rewind(cp_id) => {
                match self.sessions.rewind(cp_id.as_deref(), &self.workspace_root) {
                    Ok((cp, restored_files)) => {
                        self.messages.truncate(cp.message_count);
                        self.recompute_context();
                        self.push_system_note(format!(
                            "Rewound to `{}` (restored {restored_files} workspace file snapshot(s)).",
                            cp.id
                        ));
                    }
                    Err(e) => self.push_system_note(format!("⚠ Rewind failed: {e}")),
                }
                HarnessAction::None
            }
            ParsedCommand::Export(path) => {
                let target = path
                    .unwrap_or_else(|| format!("rago_transcript_{}.md", self.sessions.active_id()));
                HarnessAction::ExportTranscript(target)
            }
            ParsedCommand::Quit => {
                self.should_quit = true;
                HarnessAction::Quit
            }
            ParsedCommand::Context => {
                self.recompute_context();
                let report = self.context_breakdown.format_report();
                self.push_system_note(report);
                HarnessAction::None
            }
            ParsedCommand::Compact(focus) => {
                let (before, after) = self.compact_local_history();
                self.push_system_note(format!(
                    "Context compacted: ~{before} -> ~{after} estimated tokens."
                ));
                HarnessAction::CompactContext(focus)
            }
            ParsedCommand::Cost | ParsedCommand::Usage => {
                self.push_system_note(format!(
                    "Usage — prompt: {}, completion: {}, total: {} tok | context: {}% ({}/{}) | est. cost: ${:.4}",
                    self.status.usage.prompt_tokens,
                    self.status.usage.completion_tokens,
                    self.status.usage.total_tokens,
                    self.context_breakdown.percent(),
                    self.context_breakdown.total_used(),
                    self.context_breakdown.max_tokens,
                    self.status.estimated_cost_usd
                ));
                HarnessAction::None
            }
            ParsedCommand::Btw(question) => {
                if question.is_empty() {
                    self.push_system_note("Usage: /btw <side question>");
                    return HarnessAction::None;
                }
                self.messages.push(ChatEntry {
                    role: ChatRole::SideNote,
                    text: format!("Side question (isolated from main history): {question}"),
                    attached_files: Vec::new(),
                });
                HarnessAction::SubmitPrompt {
                    prompt: question,
                    attached_files: Vec::new(),
                    ephemeral_btw: true,
                }
            }
            ParsedCommand::AddDir(dir) => {
                if dir.is_empty() {
                    self.push_system_note("Usage: /add-dir <directory_path>");
                    return HarnessAction::None;
                }
                match self.file_picker.add_allowed_dir(&dir) {
                    Ok(canon) => {
                        self.loaded_settings
                            .settings
                            .context
                            .extra_allowed_dirs
                            .push(canon.clone());
                        self.push_system_note(format!(
                            "Added allowed directory: `{}`",
                            canon.display()
                        ));
                    }
                    Err(e) => self.push_system_note(format!("⚠ {e}")),
                }
                HarnessAction::None
            }
            ParsedCommand::Mention(spec) => {
                if spec.is_empty() {
                    self.file_picker.update_query("");
                    return HarnessAction::None;
                }
                match self.file_picker.read_jailed_mention(&spec) {
                    Ok((meta, _)) => {
                        let label = meta.display_label();
                        let tok = meta.estimated_tokens;
                        self.composer.attached_files.push(meta);
                        self.recompute_context();
                        self.push_system_note(format!("Attached `{label}` (~{tok} tokens)."));
                    }
                    Err(e) => self.push_system_note(format!("⚠ {e}")),
                }
                HarnessAction::None
            }
            ParsedCommand::SetupOpen => {
                self.setup_wizard = SetupWizardState::new();
                self.active_modal = ActiveModal::SetupWizard;
                HarnessAction::None
            }
            ParsedCommand::ModelOpen => {
                self.model_modal.open_at(self.model_catalog.active_index());
                HarnessAction::None
            }
            ParsedCommand::ModelSelect(q) => match self.model_catalog.select_by_query(&q) {
                Ok(entry) => {
                    let cloned = entry.clone();
                    self.loaded_settings.settings.model.provider = cloned.provider.clone();
                    self.loaded_settings.settings.model.model_id = cloned.model_id.clone();
                    self.status.model_label = cloned.key();
                    self.push_system_note(format!("Switched model to `{}`.", cloned.key()));
                    HarnessAction::SwitchModel(cloned)
                }
                Err(e) => {
                    self.push_system_note(format!("⚠ {e}"));
                    HarnessAction::None
                }
            },
            ParsedCommand::ModelAdd {
                provider,
                model_id,
                base_url,
                api_key_env,
            } => {
                let mut entry = ModelProfileEntry::new(provider, model_id, "Custom");
                if let Some(u) = base_url {
                    entry = entry.with_base_url(u);
                }
                if let Some(e) = api_key_env {
                    entry = entry.with_api_key_env(e);
                }
                match self.model_catalog.register_profile(entry.clone()) {
                    Ok(idx) => {
                        let _ = self.model_catalog.select_by_index(idx);
                        self.loaded_settings.settings.model.provider = entry.provider.clone();
                        self.loaded_settings.settings.model.model_id = entry.model_id.clone();
                        self.status.model_label = entry.key();
                        self.push_system_note(format!(
                            "Registered & switched to `{}` ({}).",
                            entry.key(),
                            entry.display_endpoint()
                        ));
                        HarnessAction::SwitchModel(entry)
                    }
                    Err(e) => {
                        self.push_system_note(format!("⚠ {e}"));
                        HarnessAction::None
                    }
                }
            }
            ParsedCommand::Connect {
                provider,
                api_key_env,
            } => {
                if provider.is_empty() {
                    self.push_system_note("Usage: /connect <provider> [ENV_VAR_NAME]");
                    return HarnessAction::None;
                }
                let env_var = api_key_env
                    .unwrap_or_else(|| format!("{}_API_KEY", provider.to_ascii_uppercase()));
                let present = std::env::var(&env_var).is_ok_and(|v| !v.trim().is_empty());
                self.push_system_note(format!(
                    "Provider `{provider}` credential env `{env_var}`: {}.",
                    if present {
                        "detected (secret value never echoed)"
                    } else {
                        "not set yet — export it in your shell"
                    }
                ));
                HarnessAction::None
            }
            ParsedCommand::Effort(raw) => match ReasoningEffort::parse(&raw) {
                Some(eff) => {
                    self.loaded_settings.settings.model.reasoning_effort = eff;
                    self.push_system_note(format!(
                        "Reasoning effort set to `{}` (max_output_tokens={}).",
                        eff.label(),
                        eff.recommended_max_output_tokens()
                    ));
                    HarnessAction::None
                }
                None => {
                    self.push_system_note("Usage: /effort <low|medium|high|max>");
                    HarnessAction::None
                }
            },
            ParsedCommand::OutputStyle(raw) => match OutputStyle::parse(&raw) {
                Some(st) => {
                    self.loaded_settings.settings.model.output_style = st;
                    self.push_system_note(format!("Output style set to `{}`.", st.label()));
                    HarnessAction::None
                }
                None => {
                    self.push_system_note(
                        "Usage: /output-style <concise|standard|explanatory|patch-only>",
                    );
                    HarnessAction::None
                }
            },
            ParsedCommand::PermissionsOpen => {
                self.active_modal = ActiveModal::Permissions;
                self.modal_selected = 0;
                HarnessAction::None
            }
            ParsedCommand::PermissionsReset => {
                self.push_system_note("Clearing SessionApprovalCache...");
                HarnessAction::ResetPolicySession
            }
            ParsedCommand::ApprovalPolicySet(raw) => match ApprovalPolicy::parse(&raw) {
                Some(ap) => {
                    self.loaded_settings.settings.modes.approval_policy = ap;
                    self.push_system_note(format!("Approval policy set to `{}`.", ap.label()));
                    HarnessAction::None
                }
                None => {
                    self.push_system_note(
                        "Usage: /permissions <on-request|auto-edit|dont-ask|never|reset>",
                    );
                    HarnessAction::None
                }
            },
            ParsedCommand::SandboxSet { mode, network } => {
                if let Some(sm) = SandboxMode::parse(&mode) {
                    self.loaded_settings.settings.modes.sandbox_mode = sm;
                }
                if let Some(net) = network {
                    self.loaded_settings.settings.modes.network_access = net;
                }
                let eff = self.effective_policy();
                self.push_system_note(format!(
                    "Sandbox: `{}` (network={}) -> effective capabilities: {:?}",
                    self.loaded_settings.settings.modes.sandbox_mode.label(),
                    self.loaded_settings.settings.modes.network_access,
                    eff.allowed_capabilities
                ));
                HarnessAction::None
            }
            ParsedCommand::Guardian(arg) => {
                match arg.as_deref() {
                    Some("on") => self.loaded_settings.settings.guardian.enabled = true,
                    Some("off") => self.loaded_settings.settings.guardian.enabled = false,
                    _ => {}
                }
                let g = &self.loaded_settings.settings.guardian;
                self.push_system_note(format!(
                    "🛡️ Guardian: enabled={}, mask_pii={}, canary={}, interventions={}",
                    g.enabled, g.mask_pii, g.canary, self.status.guardian_interventions
                ));
                HarnessAction::None
            }
            ParsedCommand::ConfigOpen => {
                self.active_modal = ActiveModal::Config;
                self.modal_selected = 0;
                HarnessAction::None
            }
            ParsedCommand::ConfigSet { key, value } => {
                match self.loaded_settings.set_dotted(&key, &value) {
                    Ok(msg) => {
                        self.theme = TuiTheme::from_kind(self.loaded_settings.settings.ui.theme);
                        self.composer
                            .set_keymap(self.loaded_settings.settings.ui.editor_keymap);
                        self.recompute_context();
                        self.push_system_note(format!("Updated config: {msg}"));
                    }
                    Err(e) => self.push_system_note(format!("⚠ {e}")),
                }
                HarnessAction::None
            }
            ParsedCommand::ConfigSave => HarnessAction::SaveLocalConfig,
            ParsedCommand::DebugConfig => {
                let report = self.loaded_settings.format_debug_report();
                self.push_system_note(report);
                HarnessAction::None
            }
            ParsedCommand::Doctor => {
                let checks = run_diagnostics(&self.loaded_settings, &self.workspace_root);
                self.push_system_note(format_diagnostics(&checks));
                HarnessAction::None
            }
            ParsedCommand::Status => {
                let eff = self.effective_policy();
                let s = &self.loaded_settings.settings;
                self.push_system_note(format!(
                    "Session `{}` | Model `{}` ({}) | Workflow `{}` | Approval `{}` | Sandbox `{}` (net={}) | Caps: {:?}",
                    self.sessions.active_id(),
                    self.status.model_label,
                    s.model.reasoning_effort.label(),
                    s.modes.workflow_mode.label(),
                    s.modes.approval_policy.label(),
                    s.modes.sandbox_mode.label(),
                    s.modes.network_access,
                    eff.allowed_capabilities
                ));
                HarnessAction::None
            }
            ParsedCommand::Statusline(flag) => {
                self.loaded_settings.settings.ui.show_statusline =
                    flag.unwrap_or(!self.loaded_settings.settings.ui.show_statusline);
                HarnessAction::None
            }
            ParsedCommand::Theme(raw) => match ThemeKind::parse(&raw) {
                Some(kind) => {
                    self.loaded_settings.settings.ui.theme = kind;
                    self.theme = TuiTheme::from_kind(kind);
                    self.push_system_note(format!("Theme switched to `{}`.", kind.label()));
                    HarnessAction::None
                }
                None => {
                    self.push_system_note("Usage: /theme <dark|light|high-contrast>");
                    HarnessAction::None
                }
            },
            ParsedCommand::ToggleVim => {
                let next = self.loaded_settings.settings.ui.editor_keymap.toggle();
                self.loaded_settings.settings.ui.editor_keymap = next;
                self.composer.set_keymap(next);
                self.push_system_note(format!("Composer keymap switched to `{}`.", next.label()));
                HarnessAction::None
            }
            ParsedCommand::Keymap(raw) => {
                let km = if raw.eq_ignore_ascii_case("vim") {
                    EditorKeymap::Vim
                } else {
                    EditorKeymap::Emacs
                };
                self.loaded_settings.settings.ui.editor_keymap = km;
                self.composer.set_keymap(km);
                self.push_system_note(format!("Composer keymap set to `{}`.", km.label()));
                HarnessAction::None
            }
            ParsedCommand::ToggleDetails => {
                let next = !self.loaded_settings.settings.ui.show_tool_details;
                self.loaded_settings.settings.ui.show_tool_details = next;
                for n in &mut self.tool_nodes {
                    n.expanded = next;
                }
                self.push_system_note(format!(
                    "Tool payload details: {}.",
                    if next { "EXPANDED" } else { "COMPACT" }
                ));
                HarnessAction::None
            }
            ParsedCommand::Plan(goal) => {
                self.loaded_settings.settings.modes.workflow_mode = WorkflowMode::Plan;
                if let Some(g) = goal {
                    self.push_user_message(&g, Vec::new());
                    return HarnessAction::SubmitPrompt {
                        prompt: format!(
                            "Create a structured implementation plan (read-only) for: {g}"
                        ),
                        attached_files: Vec::new(),
                        ephemeral_btw: false,
                    };
                }
                self.push_system_note("Entered [PLAN] mode (read-only enforced).");
                HarnessAction::None
            }
            ParsedCommand::Mode(raw) => match WorkflowMode::parse(&raw) {
                Some(m) => {
                    self.loaded_settings.settings.modes.workflow_mode = m;
                    self.push_system_note(format!("Workflow mode set to [{}].", m.label()));
                    HarnessAction::None
                }
                None => {
                    self.push_system_note("Usage: /mode <plan|build|review|ask>");
                    HarnessAction::None
                }
            },
            ParsedCommand::Diff => {
                self.diff_fullscreen = !self.diff_fullscreen;
                self.focus = if self.diff_fullscreen {
                    FocusedPane::DiffViewer
                } else {
                    FocusedPane::Input
                };
                HarnessAction::None
            }
            ParsedCommand::Review => {
                self.loaded_settings.settings.modes.workflow_mode = WorkflowMode::Review;
                let prompt = "Review the current workspace changes/diffs for bugs, logic errors, missing error handling, and edge cases.".to_string();
                self.push_user_message(&prompt, Vec::new());
                HarnessAction::SubmitPrompt {
                    prompt,
                    attached_files: Vec::new(),
                    ephemeral_btw: false,
                }
            }
            ParsedCommand::SecurityReview => {
                self.loaded_settings.settings.modes.workflow_mode = WorkflowMode::Review;
                let prompt = "Perform a security audit on pending changes (check injection, path traversal, PII/secret leakage, privilege escalation, unsafe unwrap/panic).".to_string();
                self.push_user_message(&prompt, Vec::new());
                HarnessAction::SubmitPrompt {
                    prompt,
                    attached_files: Vec::new(),
                    ephemeral_btw: false,
                }
            }
            ParsedCommand::Todos { subcmd, rest } => {
                match subcmd.as_deref() {
                    Some("add") if !rest.is_empty() => {
                        self.todos.push(TodoItem {
                            text: rest.clone(),
                            done: false,
                        });
                        self.push_system_note(format!("Added TODO #{}: {rest}", self.todos.len()));
                    }
                    Some("done") => {
                        if let Ok(idx) = rest.trim().parse::<usize>()
                            && idx >= 1
                            && idx <= self.todos.len()
                        {
                            self.todos[idx - 1].done = true;
                            self.push_system_note(format!("Marked TODO #{idx} done."));
                        }
                    }
                    Some("clear") => {
                        self.todos.clear();
                        self.push_system_note("Cleared session TODO list.");
                    }
                    _ => {
                        if self.todos.is_empty() {
                            self.push_system_note("No TODOs yet. Use `/todos add <task>`.");
                        } else {
                            let lines: Vec<String> = self
                                .todos
                                .iter()
                                .enumerate()
                                .map(|(i, t)| {
                                    format!(
                                        "  [{}] {}. {}",
                                        if t.done { "x" } else { " " },
                                        i + 1,
                                        t.text
                                    )
                                })
                                .collect();
                            self.push_system_note(format!("Session TODOs:\n{}", lines.join("\n")));
                        }
                    }
                }
                HarnessAction::None
            }
            ParsedCommand::Init => {
                let target = self.workspace_root.join("AGENTS.md");
                if target.exists() {
                    self.push_system_note(
                        "`AGENTS.md` already exists. Use `/memory` to view it or `/init --wizard` for full project init.",
                    );
                } else {
                    let starter = "# Project Guidelines (`AGENTS.md`)\n\n- Build & Test commands:\n- Architecture invariants:\n- Security & Code Style rules:\n";
                    match std::fs::write(&target, starter) {
                        Ok(()) => self
                            .push_system_note("Generated starter `AGENTS.md` in workspace root."),
                        Err(e) => {
                            self.push_system_note(format!("⚠ Failed to create AGENTS.md: {e}"))
                        }
                    }
                }
                HarnessAction::None
            }
            ParsedCommand::InitWizard => {
                self.init_wizard = InitWizardState::for_workspace(&self.workspace_root);
                self.active_modal = ActiveModal::ProjectInit;
                HarnessAction::None
            }
            ParsedCommand::Memory(sub) => {
                let target = self.workspace_root.join("AGENTS.md");
                match std::fs::read_to_string(&target) {
                    Ok(content) => {
                        let preview: String =
                            content.lines().take(20).collect::<Vec<_>>().join("\n");
                        let action = sub.unwrap_or_else(|| "show".to_string());
                        self.push_system_note(format!(
                            "Project Memory (`AGENTS.md`, {action}):\n{preview}"
                        ));
                    }
                    Err(_) => {
                        self.push_system_note("No `AGENTS.md` found. Run `/init` to create one.")
                    }
                }
                HarnessAction::None
            }
            ParsedCommand::Agents | ParsedCommand::Tools => {
                self.focus = FocusedPane::Inspector;
                HarnessAction::None
            }
            ParsedCommand::Collab(flag) => {
                self.status.collab_enabled = flag.unwrap_or(!self.status.collab_enabled);
                self.push_system_note(format!(
                    "Multi-Agent Team/Swarm collaboration mode: {}.",
                    if self.status.collab_enabled {
                        "ON"
                    } else {
                        "OFF"
                    }
                ));
                HarnessAction::None
            }
            ParsedCommand::Mcp { subcmd, args } => {
                let servers = &mut self.loaded_settings.settings.mcp_servers;
                match subcmd.as_str() {
                    "add" if args.len() >= 2 => {
                        let name = args[0].clone();
                        let endpoint = args[1].clone();
                        let transport = if endpoint.starts_with("http") {
                            "streamable-http"
                        } else {
                            "stdio"
                        };
                        servers.insert(
                            name.clone(),
                            McpServerEntry {
                                transport: transport.to_string(),
                                endpoint: endpoint.clone(),
                                enabled: true,
                            },
                        );
                        self.push_system_note(format!(
                            "Registered MCP server `{name}` ({transport}: {endpoint})."
                        ));
                    }
                    "enable" | "disable" if !args.is_empty() => {
                        let enable = subcmd == "enable";
                        if let Some(srv) = servers.get_mut(&args[0]) {
                            srv.enabled = enable;
                            self.push_system_note(format!(
                                "MCP server `{}` {}.",
                                args[0],
                                if enable { "enabled" } else { "disabled" }
                            ));
                        } else {
                            self.push_system_note(format!("⚠ Unknown MCP server `{}`.", args[0]));
                        }
                    }
                    "reload" => {
                        let count = servers.len();
                        self.push_system_note(format!(
                            "Reloaded {count} configured MCP server(s)."
                        ));
                    }
                    _ => {
                        if servers.is_empty() {
                            self.push_system_note(
                                "No MCP servers configured. Use `/mcp add <name> <cmd_or_url>`.",
                            );
                        } else {
                            let rows: Vec<String> = servers
                                .iter()
                                .map(|(n, s)| {
                                    format!(
                                        "  • {} [{}] ({}: {})",
                                        n,
                                        if s.enabled { "enabled" } else { "disabled" },
                                        s.transport,
                                        s.endpoint
                                    )
                                })
                                .collect();
                            self.push_system_note(format!("MCP Servers:\n{}", rows.join("\n")));
                        }
                    }
                }
                HarnessAction::None
            }
            ParsedCommand::Skills(sub) => {
                if sub.as_deref() == Some("reload") {
                    self.push_system_note(format!(
                        "Reloaded {} progressive-disclosure SKILL.md module(s).",
                        self.loaded_skills.len()
                    ));
                } else if self.loaded_skills.is_empty() {
                    self.push_system_note("No SKILL.md modules loaded in this session.");
                } else {
                    let list: Vec<String> = self
                        .loaded_skills
                        .iter()
                        .map(|s| {
                            format!("  • {}:{} (blake3:{})", s.namespace, s.name, s.blake3_short)
                        })
                        .collect();
                    self.push_system_note(format!("Loaded Skills:\n{}", list.join("\n")));
                }
                HarnessAction::None
            }
            ParsedCommand::Hooks => {
                let h = &self.loaded_settings.settings.hooks;
                self.push_system_note(format!(
                    "Lifecycle Hooks — PreToolUse: {}, PostToolUse: {}, OnStop: {}",
                    h.pre_tool_use.len(),
                    h.post_tool_use.len(),
                    h.on_stop.len()
                ));
                HarnessAction::None
            }
            ParsedCommand::Ps(arg) => {
                self.push_system_note(match arg {
                    Some(id) => {
                        format!("Background job command `{id}` acknowledged (0 active jobs).")
                    }
                    None => "Background Jobs (/ps): 0 active background shell jobs.".to_string(),
                });
                HarnessAction::None
            }
            ParsedCommand::Editor => HarnessAction::OpenExternalEditor,
            ParsedCommand::Help(category) => {
                let mut lines = vec![
                    "Rago Harness Commands (Shift+Tab: workflow mode | Esc Esc: rewind | !cmd: shell | @file#L1-L20):".to_string(),
                ];
                for def in &self.slash_palette.all_commands {
                    if let Some(ref cat) = category
                        && !def.category.eq_ignore_ascii_case(cat)
                    {
                        continue;
                    }
                    lines.push(format!(
                        "  [{:<9}] {:<16} — {}",
                        def.category, def.name, def.description
                    ));
                }
                self.push_system_note(lines.join("\n"));
                HarnessAction::None
            }
            ParsedCommand::Custom { name, args } => {
                if let Some(def) = self
                    .custom_commands
                    .iter()
                    .find(|c| c.name == name)
                    .cloned()
                    && let Some(tmpl) = def.custom_prompt_template
                {
                    let expanded = tmpl.replace("{{args}}", &args);
                    self.push_user_message(&expanded, Vec::new());
                    return HarnessAction::SubmitPrompt {
                        prompt: expanded,
                        attached_files: Vec::new(),
                        ephemeral_btw: false,
                    };
                }
                HarnessAction::None
            }
            ParsedCommand::Unknown(cmd) => {
                self.push_system_note(format!(
                    "Unknown command '{cmd}'. Type `/help` to list all commands."
                ));
                HarnessAction::None
            }
        }
    }
}
