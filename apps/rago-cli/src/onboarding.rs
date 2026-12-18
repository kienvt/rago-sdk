use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rago::RagoError;
use serde::{Deserialize, Serialize};

use crate::models::ModelProfileEntry;
use crate::modes::ApprovalPolicy;
use crate::settings::LoadedSettings;

/// Curated LLM provider presets shown in the interactive `rago setup` / `/setup` wizard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub display_name: &'static str,
    pub provider: &'static str,
    pub default_model: &'static str,
    pub default_base_url: Option<&'static str>,
    pub default_api_key_env: Option<&'static str>,
    pub requires_api_key: bool,
    pub description: &'static str,
}

pub fn builtin_provider_presets() -> Vec<ProviderPreset> {
    vec![
        ProviderPreset {
            id: "openai",
            display_name: "OpenAI (Responses API)",
            provider: "openai",
            default_model: "gpt-4o-mini",
            default_base_url: None,
            default_api_key_env: Some("OPENAI_API_KEY"),
            requires_api_key: true,
            description: "Official OpenAI /v1/responses API (gpt-4o-mini, gpt-5-mini, gpt-5)",
        },
        ProviderPreset {
            id: "ollama",
            display_name: "Ollama (Local — Free, No API Key)",
            provider: "openai-compat",
            default_model: "qwen2.5-coder:14b",
            default_base_url: Some("http://localhost:11434/v1"),
            default_api_key_env: None,
            requires_api_key: false,
            description: "100% local private models running via Ollama on port 11434",
        },
        ProviderPreset {
            id: "lmstudio",
            display_name: "LM Studio (Local — No API Key)",
            provider: "openai-compat",
            default_model: "qwen2.5-coder-7b-instruct",
            default_base_url: Some("http://localhost:1234/v1"),
            default_api_key_env: None,
            requires_api_key: false,
            description: "Local desktop server via LM Studio OpenAI-compatible API",
        },
        ProviderPreset {
            id: "openrouter",
            display_name: "OpenRouter (Multi-Model Gateway)",
            provider: "openai-compat",
            default_model: "anthropic/claude-sonnet-4",
            default_base_url: Some("https://openrouter.ai/api/v1"),
            default_api_key_env: Some("OPENROUTER_API_KEY"),
            requires_api_key: true,
            description: "Unified access to Claude, GPT, Gemini, Qwen via OpenRouter",
        },
        ProviderPreset {
            id: "deepseek",
            display_name: "DeepSeek API",
            provider: "openai-compat",
            default_model: "deepseek-chat",
            default_base_url: Some("https://api.deepseek.com/v1"),
            default_api_key_env: Some("DEEPSEEK_API_KEY"),
            requires_api_key: true,
            description: "DeepSeek V3 / R1 OpenAI-compatible API",
        },
        ProviderPreset {
            id: "vllm",
            display_name: "vLLM / SGLang / On-Prem Custom",
            provider: "openai-compat",
            default_model: "Qwen/Qwen2.5-72B-Instruct",
            default_base_url: Some("http://127.0.0.1:8000/v1"),
            default_api_key_env: Some("VLLM_API_KEY"),
            requires_api_key: false,
            description: "Self-hosted enterprise / air-gapped sovereign LLM endpoint",
        },
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    ChoosePreset,
    Configure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupField {
    ModelId,
    BaseUrl,
    ApiKeyEnv,
    SessionApiKey,
    SaveKeyToDotEnv,
    Scope,
    Approval,
}

impl SetupField {
    pub const ALL: [Self; 7] = [
        Self::ModelId,
        Self::BaseUrl,
        Self::ApiKeyEnv,
        Self::SessionApiKey,
        Self::SaveKeyToDotEnv,
        Self::Scope,
        Self::Approval,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::ModelId => 0,
            Self::BaseUrl => 1,
            Self::ApiKeyEnv => 2,
            Self::SessionApiKey => 3,
            Self::SaveKeyToDotEnv => 4,
            Self::Scope => 5,
            Self::Approval => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSaveScope {
    Global,
    ProjectLocal,
}

impl ConfigSaveScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "Global (~/.rago/config.toml)",
            Self::ProjectLocal => "Project Local (.rago/config.local.toml)",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Global => Self::ProjectLocal,
            Self::ProjectLocal => Self::Global,
        }
    }
}

/// Completed output from the Provider Setup Wizard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupCompletion {
    pub profile: ModelProfileEntry,
    pub scope: ConfigSaveScope,
    pub approval_policy: ApprovalPolicy,
    /// Optional secret entered interactively. NEVER written to `config.toml`;
    /// applied to env / optionally saved to `~/.rago/.env` (`0600`).
    pub entered_api_key: Option<String>,
    pub save_key_to_dotenv: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupKeyOutcome {
    Stay,
    Cancelled,
    SkipToMock,
    TestConnection,
    Complete(SetupCompletion),
}

/// State machine for the interactive Provider Setup Wizard (`rago setup` / `/setup`).
#[derive(Debug, Clone)]
pub struct SetupWizardState {
    pub step: SetupStep,
    pub presets: Vec<ProviderPreset>,
    pub selected_preset: usize,
    pub active_field: usize,
    pub provider: String,
    pub model_id: String,
    pub base_url: String,
    pub api_key_env: String,
    pub session_api_key: String,
    pub save_key_to_dotenv: bool,
    pub scope: ConfigSaveScope,
    pub approval_policy: ApprovalPolicy,
    pub status_message: Option<String>,
}

impl Default for SetupWizardState {
    fn default() -> Self {
        Self::new()
    }
}

impl SetupWizardState {
    pub fn new() -> Self {
        let presets = builtin_provider_presets();
        let mut s = Self {
            step: SetupStep::ChoosePreset,
            presets,
            selected_preset: 0,
            active_field: 0,
            provider: "openai".to_string(),
            model_id: "gpt-4o-mini".to_string(),
            base_url: String::new(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            session_api_key: String::new(),
            save_key_to_dotenv: true,
            scope: ConfigSaveScope::Global,
            approval_policy: ApprovalPolicy::OnRequest,
            status_message: None,
        };
        s.apply_selected_preset();
        s
    }

    pub fn current_preset(&self) -> Option<&ProviderPreset> {
        self.presets.get(self.selected_preset)
    }

    pub fn apply_selected_preset(&mut self) {
        if let Some(p) = self.presets.get(self.selected_preset) {
            self.provider = p.provider.to_string();
            self.model_id = p.default_model.to_string();
            self.base_url = p.default_base_url.unwrap_or_default().to_string();
            self.api_key_env = p.default_api_key_env.unwrap_or_default().to_string();
            self.session_api_key.clear();
            self.status_message = None;
        }
    }

    pub fn current_field(&self) -> SetupField {
        SetupField::ALL[self.active_field.min(SetupField::ALL.len() - 1)]
    }

    pub fn env_key_detected(&self) -> bool {
        let env_name = self.api_key_env.trim();
        !env_name.is_empty()
            && std::env::var(env_name)
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
    }

    pub fn build_completion(&self) -> Result<SetupCompletion, RagoError> {
        let provider = self.provider.trim();
        let model_id = self.model_id.trim();
        if provider.is_empty() || model_id.is_empty() {
            return Err(RagoError::InvalidSpec(
                "Provider và Model ID không được để trống".to_string(),
            ));
        }

        let label = self
            .current_preset()
            .map(|p| p.display_name)
            .unwrap_or("Custom");
        let mut profile = ModelProfileEntry::new(provider, model_id, label);
        let url = self.base_url.trim();
        if !url.is_empty() {
            profile = profile.with_base_url(url);
        }
        let env_var = self.api_key_env.trim();
        if !env_var.is_empty() {
            if env_var.starts_with("sk-") || env_var.contains(' ') {
                return Err(RagoError::InvalidSpec(
                    "API Key Env Var phải là tên biến môi trường (vd: OPENAI_API_KEY), không dán key vào ô này".to_string(),
                ));
            }
            profile = profile.with_api_key_env(env_var);
        }

        let key = self.session_api_key.trim();
        Ok(SetupCompletion {
            profile,
            scope: self.scope,
            approval_policy: self.approval_policy,
            entered_api_key: if key.is_empty() {
                None
            } else {
                Some(key.to_string())
            },
            save_key_to_dotenv: self.save_key_to_dotenv,
        })
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SetupKeyOutcome {
        match self.step {
            SetupStep::ChoosePreset => match key.code {
                KeyCode::Esc => SetupKeyOutcome::Cancelled,
                KeyCode::Char('s') | KeyCode::Char('S') => SetupKeyOutcome::SkipToMock,
                KeyCode::Up | KeyCode::Char('k') => {
                    self.selected_preset = self.selected_preset.saturating_sub(1);
                    self.apply_selected_preset();
                    SetupKeyOutcome::Stay
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.selected_preset + 1 < self.presets.len() {
                        self.selected_preset += 1;
                        self.apply_selected_preset();
                    }
                    SetupKeyOutcome::Stay
                }
                KeyCode::Enter => {
                    self.apply_selected_preset();
                    self.active_field = 0;
                    self.step = SetupStep::Configure;
                    SetupKeyOutcome::Stay
                }
                _ => SetupKeyOutcome::Stay,
            },
            SetupStep::Configure => {
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
                {
                    return self.try_complete();
                }
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T'))
                {
                    return SetupKeyOutcome::TestConnection;
                }

                match key.code {
                    KeyCode::Esc => {
                        self.step = SetupStep::ChoosePreset;
                        self.status_message = None;
                        SetupKeyOutcome::Stay
                    }
                    KeyCode::Up | KeyCode::BackTab => {
                        self.active_field = self.active_field.saturating_sub(1);
                        SetupKeyOutcome::Stay
                    }
                    KeyCode::Down | KeyCode::Tab => {
                        self.active_field = (self.active_field + 1) % SetupField::ALL.len();
                        SetupKeyOutcome::Stay
                    }
                    KeyCode::Enter => self.try_complete(),
                    KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        if matches!(
                            self.current_field(),
                            SetupField::SaveKeyToDotEnv | SetupField::Scope | SetupField::Approval
                        ) =>
                    {
                        match self.current_field() {
                            SetupField::SaveKeyToDotEnv => {
                                self.save_key_to_dotenv = !self.save_key_to_dotenv;
                            }
                            SetupField::Scope => {
                                self.scope = self.scope.toggle();
                            }
                            SetupField::Approval => {
                                self.approval_policy = self.approval_policy.cycle();
                            }
                            _ => {}
                        }
                        SetupKeyOutcome::Stay
                    }
                    KeyCode::Backspace => {
                        if let Some(buf) = self.active_text_buffer_mut() {
                            buf.pop();
                        }
                        SetupKeyOutcome::Stay
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if let Some(buf) = self.active_text_buffer_mut() {
                            buf.push(c);
                        }
                        SetupKeyOutcome::Stay
                    }
                    _ => SetupKeyOutcome::Stay,
                }
            }
        }
    }

    fn active_text_buffer_mut(&mut self) -> Option<&mut String> {
        match self.current_field() {
            SetupField::ModelId => Some(&mut self.model_id),
            SetupField::BaseUrl => Some(&mut self.base_url),
            SetupField::ApiKeyEnv => Some(&mut self.api_key_env),
            SetupField::SessionApiKey => Some(&mut self.session_api_key),
            SetupField::SaveKeyToDotEnv | SetupField::Scope | SetupField::Approval => None,
        }
    }

    fn try_complete(&mut self) -> SetupKeyOutcome {
        match self.build_completion() {
            Ok(done) => SetupKeyOutcome::Complete(done),
            Err(err) => {
                self.status_message = Some(format!("⚠ {err}"));
                SetupKeyOutcome::Stay
            }
        }
    }
}

/// Persists a `SetupCompletion` to `~/.rago/config.toml` or `.rago/config.local.toml`
/// (NEVER writing raw API keys to `config.toml`; optional secrets are written strictly to `~/.rago/.env`
/// with `0600` permissions on Unix).
pub fn apply_setup_completion(
    completion: &SetupCompletion,
    loaded: &mut LoadedSettings,
    workspace_root: &Path,
    home_dir: Option<&Path>,
) -> Result<PathBuf, RagoError> {
    loaded.settings.model.provider = completion.profile.provider.clone();
    loaded.settings.model.model_id = completion.profile.model_id.clone();
    loaded.settings.modes.approval_policy = completion.approval_policy;

    // Upsert profile cleanly into `settings.model.profiles`.
    if let Some(existing) = loaded
        .settings
        .model
        .profiles
        .iter_mut()
        .find(|p| p.key() == completion.profile.key())
    {
        *existing = completion.profile.clone();
    } else {
        loaded
            .settings
            .model
            .profiles
            .push(completion.profile.clone());
    }

    let target_path = match completion.scope {
        ConfigSaveScope::Global => {
            let home = home_dir
                .map(PathBuf::from)
                .or_else(default_home_dir)
                .ok_or_else(|| {
                    RagoError::InvalidSpec("cannot resolve HOME for global config".to_string())
                })?;
            home.join(".rago/config.toml")
        }
        ConfigSaveScope::ProjectLocal => workspace_root.join(".rago/config.local.toml"),
    };
    loaded.save_to_path(&target_path)?;

    if let (Some(env_name), Some(secret)) = (
        completion.profile.api_key_env.as_deref(),
        completion.entered_api_key.as_deref(),
    ) {
        if completion.save_key_to_dotenv {
            let env_dir = home_dir
                .map(PathBuf::from)
                .or_else(default_home_dir)
                .unwrap_or_else(|| workspace_root.to_path_buf());
            let dotenv_path = env_dir.join(".rago/.env");
            save_secret_to_dotenv(&dotenv_path, env_name, secret)?;
        }
        // Make available immediately in current CLI process without restarting.
        // SAFETY: Called on single-threaded wizard completion or startup before spawning workers.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var(env_name, secret);
        }
    }

    Ok(target_path)
}

/// Saves or updates `KEY=VALUE` inside a private `.env` file (`chmod 600` on Unix).
pub fn save_secret_to_dotenv(path: &Path, key: &str, value: &str) -> Result<(), RagoError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| RagoError::Storage(format!("failed creating .rago dir: {e}")))?;
    }
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|l| !l.trim_start().starts_with(&format!("{key}=")))
        .map(ToString::to_string)
        .collect();
    lines.push(format!("{key}={value}"));
    let content = format!("{}\n", lines.join("\n"));
    std::fs::write(path, content)
        .map_err(|e| RagoError::Storage(format!("failed writing private .env: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Loads variables from `~/.rago/.env` if present (never overwrites already-exported env vars).
pub fn load_private_dotenv(home_dir: Option<&Path>) -> usize {
    let Some(home) = home_dir.map(PathBuf::from).or_else(default_home_dir) else {
        return 0;
    };
    let path = home.join(".rago/.env");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return 0;
    };
    let mut loaded_count = 0usize;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');
            if !key.is_empty() && !val.is_empty() && std::env::var(key).is_err() {
                #[allow(unsafe_code)]
                unsafe {
                    std::env::set_var(key, val);
                }
                loaded_count += 1;
            }
        }
    }
    loaded_count
}

/// Checks whether a first-run Setup Wizard should be shown (no global/project/local config file
/// AND no active LLM env credentials / base URL configured).
pub fn needs_first_run_setup(loaded: &LoadedSettings, home_dir: Option<&Path>) -> bool {
    let has_env_creds = std::env::var("OPENAI_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
        || std::env::var("RAGO_BASE_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        || std::env::var("OPENAI_BASE_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    if has_env_creds {
        return false;
    }

    let has_saved_config = home_dir
        .map(PathBuf::from)
        .or_else(default_home_dir)
        .is_some_and(|h| h.join(".rago/config.toml").exists());
    let has_profiles = !loaded.settings.model.profiles.is_empty();
    let non_default_provider = loaded.settings.model.provider != "openai";

    !(has_saved_config || has_profiles || non_default_provider)
}

// ============================================================================
// Workspace Trust Store (First-time repository safety prompt)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrustedWorkspacesFile {
    #[serde(default)]
    trusted_paths: BTreeSet<String>,
}

/// Tracks directories explicitly trusted by the user (`~/.rago/trusted_workspaces.toml`).
#[derive(Debug, Clone)]
pub struct WorkspaceTrustStore {
    store_path: PathBuf,
    trusted: BTreeSet<String>,
}

impl WorkspaceTrustStore {
    pub fn load(home_dir: Option<&Path>) -> Self {
        let store_path = home_dir
            .map(PathBuf::from)
            .or_else(default_home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".rago/trusted_workspaces.toml");
        let trusted = std::fs::read_to_string(&store_path)
            .ok()
            .and_then(|raw| toml::from_str::<TrustedWorkspacesFile>(&raw).ok())
            .map(|f| f.trusted_paths)
            .unwrap_or_default();
        Self {
            store_path,
            trusted,
        }
    }

    pub fn is_trusted(&self, workspace: &Path) -> bool {
        let key = canonical_key(workspace);
        self.trusted.contains(&key)
    }

    pub fn trust_workspace(&mut self, workspace: &Path) -> Result<(), RagoError> {
        let key = canonical_key(workspace);
        self.trusted.insert(key);
        if let Some(parent) = self.store_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RagoError::Storage(format!("failed creating .rago dir: {e}")))?;
        }
        let body = toml::to_string_pretty(&TrustedWorkspacesFile {
            trusted_paths: self.trusted.clone(),
        })
        .map_err(|e| RagoError::Storage(format!("failed serializing trusted workspaces: {e}")))?;
        std::fs::write(&self.store_path, body)
            .map_err(|e| RagoError::Storage(format!("failed writing trusted workspaces: {e}")))?;
        Ok(())
    }
}

fn canonical_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    TrustAndPersist,
    ReadOnlySession,
    Quit,
}

// ============================================================================
// Project Init Wizard (`rago init` / `/init --wizard`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectStack {
    RustCargo,
    NodeTypeScript,
    Python,
    Go,
    Generic,
}

impl ProjectStack {
    pub fn label(self) -> &'static str {
        match self {
            Self::RustCargo => "Rust (Cargo)",
            Self::NodeTypeScript => "Node.js / TypeScript",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Generic => "Generic Workspace",
        }
    }

    pub fn quality_commands(self) -> &'static str {
        match self {
            Self::RustCargo => {
                "- Format: `cargo fmt --all --check`\n- Lint: `cargo clippy --workspace --all-targets -- -D warnings`\n- Test: `cargo test --workspace`"
            }
            Self::NodeTypeScript => {
                "- Lint: `npm run lint`\n- Typecheck: `npm run typecheck`\n- Test: `npm test`"
            }
            Self::Python => "- Lint: `ruff check .`\n- Typecheck: `mypy .`\n- Test: `pytest`",
            Self::Go => "- Format: `gofmt -l .`\n- Vet: `go vet ./...`\n- Test: `go test ./...`",
            Self::Generic => "- Always verify build and test suites before concluding changes.",
        }
    }
}

/// Auto-detects the primary language/build stack of `workspace_root`.
pub fn detect_project_stack(workspace_root: &Path) -> ProjectStack {
    if workspace_root.join("Cargo.toml").exists() {
        ProjectStack::RustCargo
    } else if workspace_root.join("package.json").exists() {
        ProjectStack::NodeTypeScript
    } else if workspace_root.join("pyproject.toml").exists()
        || workspace_root.join("requirements.txt").exists()
    {
        ProjectStack::Python
    } else if workspace_root.join("go.mod").exists() {
        ProjectStack::Go
    } else {
        ProjectStack::Generic
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitKeyOutcome {
    Stay,
    Cancelled,
    Execute,
}

/// Interactive checkbox state for `rago init` / Project Init Modal.
#[derive(Debug, Clone)]
pub struct InitWizardState {
    pub stack: ProjectStack,
    pub selected_idx: usize,
    pub create_agents_md: bool,
    pub create_project_config: bool,
    pub create_sample_command: bool,
    pub update_gitignore: bool,
}

impl InitWizardState {
    pub fn for_workspace(workspace_root: &Path) -> Self {
        Self {
            stack: detect_project_stack(workspace_root),
            selected_idx: 0,
            create_agents_md: true,
            create_project_config: true,
            create_sample_command: true,
            update_gitignore: true,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> InitKeyOutcome {
        match key.code {
            KeyCode::Esc => InitKeyOutcome::Cancelled,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_idx = self.selected_idx.saturating_sub(1);
                InitKeyOutcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected_idx = (self.selected_idx + 1).min(3);
                InitKeyOutcome::Stay
            }
            KeyCode::Char(' ') => {
                match self.selected_idx {
                    0 => self.create_agents_md = !self.create_agents_md,
                    1 => self.create_project_config = !self.create_project_config,
                    2 => self.create_sample_command = !self.create_sample_command,
                    _ => self.update_gitignore = !self.update_gitignore,
                }
                InitKeyOutcome::Stay
            }
            KeyCode::Enter => InitKeyOutcome::Execute,
            _ => InitKeyOutcome::Stay,
        }
    }

    /// Scaffolds the selected workspace artifacts idempotently (never overwrites existing files).
    pub fn apply(&self, workspace_root: &Path) -> Result<Vec<String>, RagoError> {
        let mut actions = Vec::new();

        if self.create_agents_md {
            let path = workspace_root.join("AGENTS.md");
            if path.exists() {
                actions.push("skipped `AGENTS.md` (already exists)".to_string());
            } else {
                let body = format!(
                    "# AGENTS.md — Workspace Guidelines\n\n\
                     - Detected stack: **{}**\n\
                     - Keep edits minimal, safe, and verified.\n\n\
                     ## Verification Gates\n{}\n",
                    self.stack.label(),
                    self.stack.quality_commands()
                );
                std::fs::write(&path, body)
                    .map_err(|e| RagoError::Storage(format!("failed writing AGENTS.md: {e}")))?;
                actions.push(format!("created `AGENTS.md` ({})", self.stack.label()));
            }
        }

        if self.create_project_config {
            let rago_dir = workspace_root.join(".rago");
            std::fs::create_dir_all(&rago_dir)
                .map_err(|e| RagoError::Storage(format!("failed creating .rago/: {e}")))?;
            let cfg_path = rago_dir.join("config.toml");
            if cfg_path.exists() {
                actions.push("skipped `.rago/config.toml` (already exists)".to_string());
            } else {
                let cfg = "# Project shared Rago Harness configuration (safe to commit — NEVER put raw API keys here)\n\
[modes]\n\
workflow_mode = \"build\"\n\
approval_policy = \"on_request\"\n\
sandbox_mode = \"workspace_write\"\n\
network_access = false\n\n\
[context]\n\
max_tool_output_bytes = 16384\n\
checkpointing_enabled = true\n";
                std::fs::write(&cfg_path, cfg).map_err(|e| {
                    RagoError::Storage(format!("failed writing .rago/config.toml: {e}"))
                })?;
                actions.push("created `.rago/config.toml`".to_string());
            }
        }

        if self.create_sample_command {
            let cmd_dir = workspace_root.join(".rago/commands");
            std::fs::create_dir_all(&cmd_dir)
                .map_err(|e| RagoError::Storage(format!("failed creating .rago/commands/: {e}")))?;
            let sample_path = cmd_dir.join("quick-review.toml");
            if sample_path.exists() {
                actions.push(
                    "skipped `.rago/commands/quick-review.toml` (already exists)".to_string(),
                );
            } else {
                let cmd_toml = format!(
                    "description = \"Quick code & security review for current {} diff\"\n\
                     prompt = \"Inspect pending workspace changes for correctness, edge cases, security issues, and run verification checks.\"\n",
                    self.stack.label()
                );
                std::fs::write(&sample_path, cmd_toml).map_err(|e| {
                    RagoError::Storage(format!("failed writing sample command: {e}"))
                })?;
                actions.push("created `.rago/commands/quick-review.toml`".to_string());
            }
        }

        if self.update_gitignore {
            let gi_path = workspace_root.join(".gitignore");
            let existing = std::fs::read_to_string(&gi_path).unwrap_or_default();
            let mut to_add = Vec::new();
            for entry in [".rago/config.local.toml", ".rago/rago.db", ".rago/.env"] {
                if !existing
                    .lines()
                    .any(|l| l.trim() == entry || l.trim() == ".rago/")
                {
                    to_add.push(entry);
                }
            }
            if to_add.is_empty() {
                actions.push("`.gitignore` already ignores local Rago state".to_string());
            } else {
                let mut updated = existing;
                if !updated.is_empty() && !updated.ends_with('\n') {
                    updated.push('\n');
                }
                updated.push_str("\n# Rago CLI local private state\n");
                for e in &to_add {
                    updated.push_str(e);
                    updated.push('\n');
                }
                std::fs::write(&gi_path, updated)
                    .map_err(|e| RagoError::Storage(format!("failed updating .gitignore: {e}")))?;
                actions.push(format!("updated `.gitignore` (+{} entries)", to_add.len()));
            }
        }

        Ok(actions)
    }
}

/// Performs a lightweight live connectivity check for the currently edited Setup Wizard config
/// (checks required env var / key presence, and verifies HTTP reachability of local/custom base URLs).
pub async fn test_setup_connectivity(wizard: &SetupWizardState) -> String {
    let provider = wizard.provider.trim();
    let env_name = wizard.api_key_env.trim();
    let has_key = !wizard.session_api_key.trim().is_empty() || wizard.env_key_detected();

    if provider == "openai" && !has_key {
        return format!(
            "✗ Missing `{env_name}` — export `{env_name}` or type a key in Session API Key."
        );
    }

    let url = wizard.base_url.trim();
    if !url.is_empty() {
        let parsed = url
            .trim_start_matches("http://")
            .trim_start_matches("https://");
        let host_port = parsed.split('/').next().unwrap_or("");
        let addr = if host_port.contains(':') {
            host_port.to_string()
        } else if url.starts_with("https://") {
            format!("{host_port}:443")
        } else {
            format!("{host_port}:80")
        };
        match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::net::TcpStream::connect(&addr),
        )
        .await
        {
            Ok(Ok(_)) => {
                if !env_name.is_empty() && !has_key {
                    return format!(
                        "✓ Endpoint `{addr}` reachable (note: `{env_name}` not set yet)."
                    );
                }
                return format!("✓ Endpoint `{addr}` reachable and credentials ready!");
            }
            Ok(Err(e)) => {
                return format!("✗ Could not reach `{addr}` ({e}). Is the server running?");
            }
            Err(_) => {
                return format!("✗ Timed out connecting to `{addr}` (2s).");
            }
        }
    }

    format!(
        "✓ `{provider}:{}` credentials ready (`{env_name}` detected).",
        wizard.model_id.trim()
    )
}

fn default_home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn setup_wizard_selects_ollama_preset_and_saves_without_raw_secrets_in_config_toml() {
        let dir = tempdir().unwrap();
        let home = tempdir().unwrap();

        let mut wiz = SetupWizardState::new();
        // Move down to preset #1 (Ollama) and enter Configure step.
        wiz.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(wiz.current_preset().unwrap().id, "ollama");
        wiz.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(wiz.step, SetupStep::Configure);

        // Save to global scope.
        let outcome = wiz.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let SetupKeyOutcome::Complete(done) = outcome else {
            panic!("expected Complete, got {outcome:?}");
        };
        assert_eq!(done.profile.provider, "openai-compat");
        assert_eq!(
            done.profile.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );

        let mut loaded = LoadedSettings::load_from_env(dir.path()).unwrap();
        let saved_path =
            apply_setup_completion(&done, &mut loaded, dir.path(), Some(home.path())).unwrap();
        assert_eq!(saved_path, home.path().join(".rago/config.toml"));
        let raw = std::fs::read_to_string(&saved_path).unwrap();
        assert!(raw.contains("qwen2.5-coder:14b"));
        assert!(!raw.contains("sk-"));
    }

    #[test]
    fn workspace_trust_store_persists_canonical_paths() {
        let ws = tempdir().unwrap();
        let home = tempdir().unwrap();
        let mut store = WorkspaceTrustStore::load(Some(home.path()));
        assert!(!store.is_trusted(ws.path()));

        store.trust_workspace(ws.path()).unwrap();
        let reloaded = WorkspaceTrustStore::load(Some(home.path()));
        assert!(reloaded.is_trusted(ws.path()));
    }

    #[test]
    fn init_wizard_detects_rust_stack_and_scaffolds_files_idempotently() {
        let ws = tempdir().unwrap();
        std::fs::write(ws.path().join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        let wiz = InitWizardState::for_workspace(ws.path());
        assert_eq!(wiz.stack, ProjectStack::RustCargo);

        let actions = wiz.apply(ws.path()).unwrap();
        assert_eq!(actions.len(), 4);
        assert!(ws.path().join("AGENTS.md").exists());
        assert!(ws.path().join(".rago/config.toml").exists());
        assert!(ws.path().join(".rago/commands/quick-review.toml").exists());
        let gi = std::fs::read_to_string(ws.path().join(".gitignore")).unwrap();
        assert!(gi.contains(".rago/config.local.toml"));
        assert!(
            std::fs::read_to_string(ws.path().join("AGENTS.md"))
                .unwrap()
                .contains("cargo clippy")
        );

        // Second run is idempotent!
        let second = wiz.apply(ws.path()).unwrap();
        assert!(second.iter().any(|a| a.contains("skipped `AGENTS.md`")));
    }
}
