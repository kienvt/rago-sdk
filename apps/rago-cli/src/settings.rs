use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rago::RagoError;
use serde::{Deserialize, Serialize};

use crate::models::ModelProfileEntry;
use crate::modes::{
    ApprovalPolicy, EditorKeymap, OutputStyle, ReasoningEffort, SandboxMode, WorkflowMode,
};
use crate::theme::ThemeKind;

/// Identifies which configuration layer supplied the effective value for `/debug-config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingSource {
    Default,
    GlobalFile(PathBuf),
    ProjectFile(PathBuf),
    LocalFile(PathBuf),
    EnvVar(String),
    CliOverride,
    RuntimeEdit,
}

impl SettingSource {
    pub fn label(&self) -> String {
        match self {
            Self::Default => "default".to_string(),
            Self::GlobalFile(p) => format!("global:{}", p.display()),
            Self::ProjectFile(p) => format!("project:{}", p.display()),
            Self::LocalFile(p) => format!("local:{}", p.display()),
            Self::EnvVar(k) => format!("env:{k}"),
            Self::CliOverride => "cli-flag".to_string(),
            Self::RuntimeEdit => "runtime(/config)".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSettings {
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_model_id")]
    pub model_id: String,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub output_style: OutputStyle,
    #[serde(default)]
    pub profiles: Vec<ModelProfileEntry>,
}

fn default_provider() -> String {
    "openai".to_string()
}

fn default_model_id() -> String {
    "gpt-5-mini".to_string()
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model_id: default_model_id(),
            reasoning_effort: ReasoningEffort::Medium,
            output_style: OutputStyle::Standard,
            profiles: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModeSettings {
    #[serde(default)]
    pub workflow_mode: WorkflowMode,
    #[serde(default)]
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub network_access: bool,
}

impl Default for ModeSettings {
    fn default() -> Self {
        Self {
            workflow_mode: WorkflowMode::Build,
            approval_policy: ApprovalPolicy::OnRequest,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            network_access: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSettings {
    #[serde(default = "default_max_context")]
    pub max_context_tokens: usize,
    #[serde(default = "default_max_tool_bytes")]
    pub max_tool_output_bytes: usize,
    #[serde(default = "default_auto_compact_pct")]
    pub auto_compact_percent: u16,
    #[serde(default = "default_true")]
    pub checkpointing_enabled: bool,
    #[serde(default)]
    pub extra_allowed_dirs: Vec<PathBuf>,
}

fn default_max_context() -> usize {
    24_000
}
fn default_max_tool_bytes() -> usize {
    16_384
}
fn default_auto_compact_pct() -> u16 {
    85
}
fn default_true() -> bool {
    true
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            max_context_tokens: default_max_context(),
            max_tool_output_bytes: default_max_tool_bytes(),
            auto_compact_percent: default_auto_compact_pct(),
            checkpointing_enabled: true,
            extra_allowed_dirs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiSettings {
    #[serde(default)]
    pub theme: ThemeKind,
    #[serde(default)]
    pub editor_keymap: EditorKeymap,
    #[serde(default = "default_true")]
    pub show_statusline: bool,
    #[serde(default)]
    pub show_tool_details: bool,
    #[serde(default = "default_true")]
    pub mouse_scroll: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme: ThemeKind::Dark,
            editor_keymap: EditorKeymap::Emacs,
            show_statusline: true,
            show_tool_details: false,
            mouse_scroll: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardianSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub mask_pii: bool,
    #[serde(default = "default_true")]
    pub canary: bool,
}

impl Default for GuardianSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            mask_pii: true,
            canary: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerEntry {
    pub transport: String,
    pub endpoint: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookSettings {
    #[serde(default)]
    pub pre_tool_use: Vec<String>,
    #[serde(default)]
    pub post_tool_use: Vec<String>,
    #[serde(default)]
    pub on_stop: Vec<String>,
}

/// Complete hierarchical settings model for `apps/rago-cli` (`config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RagoSettings {
    #[serde(default)]
    pub model: ModelSettings,
    #[serde(default)]
    pub modes: ModeSettings,
    #[serde(default)]
    pub context: ContextSettings,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub guardian: GuardianSettings,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerEntry>,
    #[serde(default)]
    pub hooks: HookSettings,
}

/// Partial overlay struct used when merging TOML layers so unset fields never clobber lower layers.
#[derive(Debug, Clone, Default, Deserialize)]
struct PartialSettings {
    model: Option<PartialModel>,
    modes: Option<PartialModes>,
    context: Option<PartialContext>,
    ui: Option<PartialUi>,
    guardian: Option<PartialGuardian>,
    #[serde(default)]
    mcp_servers: BTreeMap<String, McpServerEntry>,
    hooks: Option<HookSettings>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialModel {
    provider: Option<String>,
    model_id: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    output_style: Option<OutputStyle>,
    profiles: Option<Vec<ModelProfileEntry>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialModes {
    workflow_mode: Option<WorkflowMode>,
    approval_policy: Option<ApprovalPolicy>,
    sandbox_mode: Option<SandboxMode>,
    network_access: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialContext {
    max_context_tokens: Option<usize>,
    max_tool_output_bytes: Option<usize>,
    auto_compact_percent: Option<u16>,
    checkpointing_enabled: Option<bool>,
    extra_allowed_dirs: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialUi {
    theme: Option<ThemeKind>,
    editor_keymap: Option<EditorKeymap>,
    show_statusline: Option<bool>,
    show_tool_details: Option<bool>,
    mouse_scroll: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PartialGuardian {
    enabled: Option<bool>,
    mask_pii: Option<bool>,
    canary: Option<bool>,
}

/// Loaded settings paired with exact per-key provenance for `/debug-config`.
#[derive(Debug, Clone)]
pub struct LoadedSettings {
    pub settings: RagoSettings,
    pub provenance: BTreeMap<String, SettingSource>,
    pub searched_paths: Vec<(PathBuf, bool)>,
}

impl Default for LoadedSettings {
    fn default() -> Self {
        let mut prov = BTreeMap::new();
        for key in [
            "model.provider",
            "model.model_id",
            "model.reasoning_effort",
            "model.output_style",
            "modes.workflow_mode",
            "modes.approval_policy",
            "modes.sandbox_mode",
            "modes.network_access",
            "context.max_context_tokens",
            "context.max_tool_output_bytes",
            "context.checkpointing_enabled",
            "ui.theme",
            "ui.editor_keymap",
            "ui.show_statusline",
            "ui.show_tool_details",
            "guardian.enabled",
            "guardian.mask_pii",
            "guardian.canary",
        ] {
            prov.insert(key.to_string(), SettingSource::Default);
        }
        Self {
            settings: RagoSettings::default(),
            provenance: prov,
            searched_paths: Vec::new(),
        }
    }
}

impl LoadedSettings {
    /// Loads hierarchical settings in strict precedence order:
    /// 1. Built-in defaults
    /// 2. Global user config (`~/.rago/config.toml`)
    /// 3. Project shared config (`<project>/.rago/config.toml`)
    /// 4. Local gitignored override (`<project>/.rago/config.local.toml`)
    /// 5. Environment variables (`RAGO_MODEL`, `RAGO_APPROVAL_POLICY`, `RAGO_SANDBOX_MODE`, `RAGO_THEME`, `RAGO_EFFORT`)
    pub fn load_layered(
        global_config_path: Option<&Path>,
        project_root: &Path,
        env_overrides: &BTreeMap<String, String>,
    ) -> Result<Self, RagoError> {
        let mut loaded = Self::default();

        let layers: Vec<(PathBuf, SettingSource)> = [
            global_config_path
                .map(|p| (p.to_path_buf(), SettingSource::GlobalFile(p.to_path_buf()))),
            Some((
                project_root.join(".rago/config.toml"),
                SettingSource::ProjectFile(project_root.join(".rago/config.toml")),
            )),
            Some((
                project_root.join(".rago/config.local.toml"),
                SettingSource::LocalFile(project_root.join(".rago/config.local.toml")),
            )),
        ]
        .into_iter()
        .flatten()
        .collect();

        for (path, source) in layers {
            let exists = path.exists();
            loaded.searched_paths.push((path.clone(), exists));
            if !exists {
                continue;
            }
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                RagoError::Storage(format!("failed to read config '{}': {e}", path.display()))
            })?;
            let partial: PartialSettings = toml::from_str(&raw).map_err(|e| {
                RagoError::InvalidSpec(format!("invalid TOML in '{}': {e}", path.display()))
            })?;
            loaded.apply_partial(partial, source);
        }

        // Layer 5: Environment variable overrides.
        if let Some(model_val) = env_overrides.get("RAGO_MODEL") {
            if let Some((prov, mid)) = model_val.split_once(':') {
                loaded.settings.model.provider = prov.to_string();
                loaded.settings.model.model_id = mid.to_string();
                loaded.provenance.insert(
                    "model.provider".to_string(),
                    SettingSource::EnvVar("RAGO_MODEL".to_string()),
                );
                loaded.provenance.insert(
                    "model.model_id".to_string(),
                    SettingSource::EnvVar("RAGO_MODEL".to_string()),
                );
            } else {
                loaded.settings.model.model_id = model_val.clone();
                loaded.provenance.insert(
                    "model.model_id".to_string(),
                    SettingSource::EnvVar("RAGO_MODEL".to_string()),
                );
            }
        }
        if let Some(ap) = env_overrides
            .get("RAGO_APPROVAL_POLICY")
            .and_then(|v| ApprovalPolicy::parse(v))
        {
            loaded.settings.modes.approval_policy = ap;
            loaded.provenance.insert(
                "modes.approval_policy".to_string(),
                SettingSource::EnvVar("RAGO_APPROVAL_POLICY".to_string()),
            );
        }
        if let Some(sm) = env_overrides
            .get("RAGO_SANDBOX_MODE")
            .and_then(|v| SandboxMode::parse(v))
        {
            loaded.settings.modes.sandbox_mode = sm;
            loaded.provenance.insert(
                "modes.sandbox_mode".to_string(),
                SettingSource::EnvVar("RAGO_SANDBOX_MODE".to_string()),
            );
        }
        if let Some(th) = env_overrides
            .get("RAGO_THEME")
            .and_then(|v| ThemeKind::parse(v))
        {
            loaded.settings.ui.theme = th;
            loaded.provenance.insert(
                "ui.theme".to_string(),
                SettingSource::EnvVar("RAGO_THEME".to_string()),
            );
        }
        if let Some(eff) = env_overrides
            .get("RAGO_EFFORT")
            .and_then(|v| ReasoningEffort::parse(v))
        {
            loaded.settings.model.reasoning_effort = eff;
            loaded.provenance.insert(
                "model.reasoning_effort".to_string(),
                SettingSource::EnvVar("RAGO_EFFORT".to_string()),
            );
        }

        Ok(loaded)
    }

    pub fn load_from_env(project_root: &Path) -> Result<Self, RagoError> {
        let global_path =
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rago/config.toml"));
        let mut env_map = BTreeMap::new();
        for key in [
            "RAGO_MODEL",
            "RAGO_APPROVAL_POLICY",
            "RAGO_SANDBOX_MODE",
            "RAGO_THEME",
            "RAGO_EFFORT",
        ] {
            if let Ok(val) = std::env::var(key)
                && !val.trim().is_empty()
            {
                env_map.insert(key.to_string(), val);
            }
        }
        Self::load_layered(global_path.as_deref(), project_root, &env_map)
    }

    fn apply_partial(&mut self, partial: PartialSettings, source: SettingSource) {
        if let Some(m) = partial.model {
            if let Some(v) = m.provider {
                self.settings.model.provider = v;
                self.provenance
                    .insert("model.provider".to_string(), source.clone());
            }
            if let Some(v) = m.model_id {
                self.settings.model.model_id = v;
                self.provenance
                    .insert("model.model_id".to_string(), source.clone());
            }
            if let Some(v) = m.reasoning_effort {
                self.settings.model.reasoning_effort = v;
                self.provenance
                    .insert("model.reasoning_effort".to_string(), source.clone());
            }
            if let Some(v) = m.output_style {
                self.settings.model.output_style = v;
                self.provenance
                    .insert("model.output_style".to_string(), source.clone());
            }
            if let Some(profiles) = m.profiles {
                self.settings.model.profiles.extend(profiles);
            }
        }
        if let Some(md) = partial.modes {
            if let Some(v) = md.workflow_mode {
                self.settings.modes.workflow_mode = v;
                self.provenance
                    .insert("modes.workflow_mode".to_string(), source.clone());
            }
            if let Some(v) = md.approval_policy {
                self.settings.modes.approval_policy = v;
                self.provenance
                    .insert("modes.approval_policy".to_string(), source.clone());
            }
            if let Some(v) = md.sandbox_mode {
                self.settings.modes.sandbox_mode = v;
                self.provenance
                    .insert("modes.sandbox_mode".to_string(), source.clone());
            }
            if let Some(v) = md.network_access {
                self.settings.modes.network_access = v;
                self.provenance
                    .insert("modes.network_access".to_string(), source.clone());
            }
        }
        if let Some(ctx) = partial.context {
            if let Some(v) = ctx.max_context_tokens {
                self.settings.context.max_context_tokens = v;
                self.provenance
                    .insert("context.max_context_tokens".to_string(), source.clone());
            }
            if let Some(v) = ctx.max_tool_output_bytes {
                self.settings.context.max_tool_output_bytes = v;
                self.provenance
                    .insert("context.max_tool_output_bytes".to_string(), source.clone());
            }
            if let Some(v) = ctx.auto_compact_percent {
                self.settings.context.auto_compact_percent = v;
            }
            if let Some(v) = ctx.checkpointing_enabled {
                self.settings.context.checkpointing_enabled = v;
                self.provenance
                    .insert("context.checkpointing_enabled".to_string(), source.clone());
            }
            if let Some(dirs) = ctx.extra_allowed_dirs {
                self.settings.context.extra_allowed_dirs.extend(dirs);
            }
        }
        if let Some(ui) = partial.ui {
            if let Some(v) = ui.theme {
                self.settings.ui.theme = v;
                self.provenance
                    .insert("ui.theme".to_string(), source.clone());
            }
            if let Some(v) = ui.editor_keymap {
                self.settings.ui.editor_keymap = v;
                self.provenance
                    .insert("ui.editor_keymap".to_string(), source.clone());
            }
            if let Some(v) = ui.show_statusline {
                self.settings.ui.show_statusline = v;
                self.provenance
                    .insert("ui.show_statusline".to_string(), source.clone());
            }
            if let Some(v) = ui.show_tool_details {
                self.settings.ui.show_tool_details = v;
                self.provenance
                    .insert("ui.show_tool_details".to_string(), source.clone());
            }
            if let Some(v) = ui.mouse_scroll {
                self.settings.ui.mouse_scroll = v;
            }
        }
        if let Some(g) = partial.guardian {
            if let Some(v) = g.enabled {
                self.settings.guardian.enabled = v;
                self.provenance
                    .insert("guardian.enabled".to_string(), source.clone());
            }
            if let Some(v) = g.mask_pii {
                self.settings.guardian.mask_pii = v;
                self.provenance
                    .insert("guardian.mask_pii".to_string(), source.clone());
            }
            if let Some(v) = g.canary {
                self.settings.guardian.canary = v;
                self.provenance
                    .insert("guardian.canary".to_string(), source.clone());
            }
        }
        for (name, srv) in partial.mcp_servers {
            self.settings.mcp_servers.insert(name, srv);
        }
        if let Some(hooks) = partial.hooks {
            self.settings.hooks.pre_tool_use.extend(hooks.pre_tool_use);
            self.settings
                .hooks
                .post_tool_use
                .extend(hooks.post_tool_use);
            self.settings.hooks.on_stop.extend(hooks.on_stop);
        }
    }

    /// Sets a dotted configuration key at runtime (used by `/config set <key> <value>`).
    pub fn set_dotted(&mut self, key: &str, value: &str) -> Result<String, RagoError> {
        let k = key.trim().to_ascii_lowercase();
        let v = value.trim();
        match k.as_str() {
            "model.provider" => self.settings.model.provider = v.to_string(),
            "model.model_id" => self.settings.model.model_id = v.to_string(),
            "model.reasoning_effort" | "effort" => {
                self.settings.model.reasoning_effort =
                    ReasoningEffort::parse(v).ok_or_else(|| {
                        RagoError::InvalidSpec("expected low|medium|high|max".to_string())
                    })?;
            }
            "model.output_style" | "output_style" => {
                self.settings.model.output_style = OutputStyle::parse(v).ok_or_else(|| {
                    RagoError::InvalidSpec(
                        "expected concise|standard|explanatory|patch-only".to_string(),
                    )
                })?;
            }
            "modes.workflow_mode" | "workflow_mode" => {
                self.settings.modes.workflow_mode = WorkflowMode::parse(v).ok_or_else(|| {
                    RagoError::InvalidSpec("expected plan|build|review|ask".to_string())
                })?;
            }
            "modes.approval_policy" | "approval_policy" => {
                self.settings.modes.approval_policy =
                    ApprovalPolicy::parse(v).ok_or_else(|| {
                        RagoError::InvalidSpec(
                            "expected on-request|auto-edit|dont-ask|never".to_string(),
                        )
                    })?;
            }
            "modes.sandbox_mode" | "sandbox_mode" => {
                self.settings.modes.sandbox_mode = SandboxMode::parse(v).ok_or_else(|| {
                    RagoError::InvalidSpec(
                        "expected read-only|workspace-write|full-access".to_string(),
                    )
                })?;
            }
            "modes.network_access" | "network_access" => {
                self.settings.modes.network_access = parse_bool(v)?;
            }
            "context.max_context_tokens" => {
                self.settings.context.max_context_tokens = v
                    .parse::<usize>()
                    .map_err(|_| RagoError::InvalidSpec("expected positive integer".to_string()))?;
            }
            "context.checkpointing_enabled" => {
                self.settings.context.checkpointing_enabled = parse_bool(v)?;
            }
            "ui.theme" | "theme" => {
                self.settings.ui.theme = ThemeKind::parse(v).ok_or_else(|| {
                    RagoError::InvalidSpec("expected dark|light|high-contrast".to_string())
                })?;
            }
            "ui.show_statusline" => self.settings.ui.show_statusline = parse_bool(v)?,
            "ui.show_tool_details" => self.settings.ui.show_tool_details = parse_bool(v)?,
            "guardian.enabled" => self.settings.guardian.enabled = parse_bool(v)?,
            "guardian.mask_pii" => self.settings.guardian.mask_pii = parse_bool(v)?,
            "guardian.canary" => self.settings.guardian.canary = parse_bool(v)?,
            _ => {
                return Err(RagoError::InvalidSpec(format!(
                    "unknown config key '{key}' (run /debug-config to list supported keys)"
                )));
            }
        }
        self.provenance
            .insert(k.clone(), SettingSource::RuntimeEdit);
        Ok(format!("{k} = {v}"))
    }

    /// Formats the `/debug-config` diagnostic report showing effective values and winning layers.
    pub fn format_debug_report(&self) -> String {
        let mut lines = vec!["=== Rago Effective Configuration (/debug-config) ===".to_string()];
        lines.push("Search Layers:".to_string());
        for (path, found) in &self.searched_paths {
            lines.push(format!(
                "  [{}] {}",
                if *found { "LOADED" } else { "absent" },
                path.display()
            ));
        }
        lines.push(String::new());
        lines.push("Effective Values & Provenance:".to_string());
        let rows = [
            ("model.provider", self.settings.model.provider.clone()),
            ("model.model_id", self.settings.model.model_id.clone()),
            (
                "model.reasoning_effort",
                self.settings.model.reasoning_effort.label().to_string(),
            ),
            (
                "model.output_style",
                self.settings.model.output_style.label().to_string(),
            ),
            (
                "modes.workflow_mode",
                self.settings.modes.workflow_mode.label().to_string(),
            ),
            (
                "modes.approval_policy",
                self.settings.modes.approval_policy.label().to_string(),
            ),
            (
                "modes.sandbox_mode",
                self.settings.modes.sandbox_mode.label().to_string(),
            ),
            (
                "modes.network_access",
                self.settings.modes.network_access.to_string(),
            ),
            (
                "context.max_context_tokens",
                self.settings.context.max_context_tokens.to_string(),
            ),
            (
                "context.checkpointing_enabled",
                self.settings.context.checkpointing_enabled.to_string(),
            ),
            ("ui.theme", self.settings.ui.theme.label().to_string()),
            (
                "ui.editor_keymap",
                self.settings.ui.editor_keymap.label().to_string(),
            ),
            (
                "guardian.enabled",
                self.settings.guardian.enabled.to_string(),
            ),
        ];
        for (k, val) in rows {
            let src = self
                .provenance
                .get(k)
                .map(SettingSource::label)
                .unwrap_or_else(|| "default".to_string());
            lines.push(format!("  {k:<30} = {val:<18} ({src})"));
        }
        lines.join("\n")
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), RagoError> {
        let serialized = toml::to_string_pretty(&self.settings)
            .map_err(|e| RagoError::Storage(format!("failed to serialize settings: {e}")))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RagoError::Storage(format!("failed to create config dir: {e}")))?;
        }
        std::fs::write(path, serialized)
            .map_err(|e| RagoError::Storage(format!("failed to write config: {e}")))
    }
}

fn parse_bool(raw: &str) -> Result<bool, RagoError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Ok(true),
        "false" | "0" | "off" | "no" => Ok(false),
        _ => Err(RagoError::InvalidSpec("expected true|false".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn merges_4_config_layers_in_strict_precedence_and_tracks_provenance() {
        let dir = tempdir().unwrap();
        let global = dir.path().join("global_config.toml");
        std::fs::write(
            &global,
            r#"
[model]
provider = "openai"
model_id = "gpt-5"
[ui]
theme = "light"
"#,
        )
        .unwrap();

        let project_dir = dir.path().join("repo");
        std::fs::create_dir_all(project_dir.join(".rago")).unwrap();
        std::fs::write(
            project_dir.join(".rago/config.toml"),
            r#"
[modes]
sandbox_mode = "read-only"
[ui]
theme = "high-contrast"
"#,
        )
        .unwrap();
        std::fs::write(
            project_dir.join(".rago/config.local.toml"),
            r#"
[modes]
approval_policy = "auto-edit"
"#,
        )
        .unwrap();

        let env = BTreeMap::from([("RAGO_EFFORT".to_string(), "high".to_string())]);
        let loaded = LoadedSettings::load_layered(Some(&global), &project_dir, &env).unwrap();

        assert_eq!(loaded.settings.model.model_id, "gpt-5");
        assert_eq!(loaded.settings.ui.theme, ThemeKind::HighContrast);
        assert_eq!(loaded.settings.modes.sandbox_mode, SandboxMode::ReadOnly);
        assert_eq!(
            loaded.settings.modes.approval_policy,
            ApprovalPolicy::AutoEdit
        );
        assert_eq!(
            loaded.settings.model.reasoning_effort,
            ReasoningEffort::High
        );

        let report = loaded.format_debug_report();
        assert!(report.contains("global:"));
        assert!(report.contains("project:"));
        assert!(report.contains("local:"));
        assert!(report.contains("env:RAGO_EFFORT"));
    }
}
