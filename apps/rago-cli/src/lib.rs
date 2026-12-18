#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod commands;
pub mod composer;
pub mod diff;
pub mod doctor;
pub mod markdown;
pub mod mentions;
pub mod models;
pub mod modes;
pub mod onboarding;
pub mod runner;
pub mod sessions;
pub mod settings;
pub mod state;
pub mod theme;
pub mod view;

pub use commands::{
    ParsedCommand, SlashCommandDef, SlashCommandPalette, builtin_slash_commands,
    load_custom_commands, parse_command,
};
pub use composer::{ComposerKeyOutcome, InputComposer};
pub use diff::{UnifiedDiff, build_unified_diff, count_diff_deltas, render_diff_lines};
pub use doctor::{DiagnosticCheck, format_diagnostics, run_diagnostics};
pub use markdown::render_markdown;
pub use mentions::{AttachedFile, WorkspaceFilePicker, parse_mention_spec};
pub use models::{ModelCatalog, ModelPickerModal, ModelProfileEntry};
pub use modes::{
    ApprovalPolicy, EditorKeymap, EffectiveRuntimePolicy, OutputStyle, ReasoningEffort,
    SandboxMode, VimMode, WorkflowMode,
};
pub use onboarding::{
    ConfigSaveScope, InitKeyOutcome, InitWizardState, ProjectStack, ProviderPreset,
    SetupCompletion, SetupField, SetupKeyOutcome, SetupStep, SetupWizardState, TrustDecision,
    WorkspaceTrustStore, apply_setup_completion, builtin_provider_presets, detect_project_stack,
    load_private_dotenv, needs_first_run_setup, save_secret_to_dotenv, test_setup_connectivity,
};
pub use runner::{HarnessRunner, HarnessRuntime, TerminalGuard};
pub use sessions::{FileSnapshot, SessionManager, SessionRecord, TurnCheckpoint};
pub use settings::{
    ContextSettings, GuardianSettings, HookSettings, LoadedSettings, McpServerEntry, ModeSettings,
    ModelSettings, RagoSettings, SettingSource, UiSettings,
};
pub use state::{
    ActiveModal, ApprovalModalState, ChatEntry, ChatRole, ContextBreakdown, FocusedPane,
    GaugeLevel, HarnessAction, HarnessAppState, LoadedSkillInfo, SubAgentNode, TodoItem,
    ToolCallNode, ToolNodeStatus, TuiStatusBar,
};
pub use theme::{ThemeKind, TuiTheme};
pub use view::render_harness;
