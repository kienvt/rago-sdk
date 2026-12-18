use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandDef {
    pub name: String,
    pub category: String,
    pub usage: String,
    pub description: String,
    /// Present for user-defined `.rago/commands/*.toml` custom commands.
    pub custom_prompt_template: Option<String>,
}

impl SlashCommandDef {
    fn builtin(name: &str, category: &str, usage: &str, description: &str) -> Self {
        Self {
            name: name.to_string(),
            category: category.to_string(),
            usage: usage.to_string(),
            description: description.to_string(),
            custom_prompt_template: None,
        }
    }
}

/// Complete catalog of ~40 built-in slash commands across 9 categories (Claude Code + Codex CLI + OpenCode + Gemini CLI + Rago Security).
pub fn builtin_slash_commands() -> Vec<SlashCommandDef> {
    vec![
        // 1. Session, Branching & Rewind
        SlashCommandDef::builtin(
            "/new",
            "session",
            "/new [title]",
            "Start a brand-new conversation session",
        ),
        SlashCommandDef::builtin(
            "/clear",
            "session",
            "/clear",
            "Clear visible messages in current session",
        ),
        SlashCommandDef::builtin(
            "/sessions",
            "session",
            "/sessions",
            "Open session browser to list/switch sessions",
        ),
        SlashCommandDef::builtin(
            "/resume",
            "session",
            "/resume [session_id]",
            "Resume a previous session by ID or prefix",
        ),
        SlashCommandDef::builtin(
            "/fork",
            "session",
            "/fork [branch_name]",
            "Fork active session into an independent branch",
        ),
        SlashCommandDef::builtin(
            "/rewind",
            "session",
            "/rewind [checkpoint_id]",
            "Rewind conversation & restore workspace file snapshots (shortcut: Esc Esc)",
        ),
        SlashCommandDef::builtin(
            "/undo",
            "session",
            "/undo",
            "Alias for /rewind (roll back last turn & edited files)",
        ),
        SlashCommandDef::builtin(
            "/export",
            "session",
            "/export [file.md]",
            "Export full transcript to a Markdown file",
        ),
        SlashCommandDef::builtin(
            "/quit",
            "session",
            "/quit",
            "Exit Rago Harness cleanly and restore terminal",
        ),
        // 2. Context & Token Optimization
        SlashCommandDef::builtin(
            "/context",
            "context",
            "/context",
            "Inspect detailed token breakdown (system, tools, files, history)",
        ),
        SlashCommandDef::builtin(
            "/compact",
            "context",
            "/compact [focus]",
            "Prune stale tool results & compact context window",
        ),
        SlashCommandDef::builtin(
            "/cost",
            "context",
            "/cost",
            "Show session prompt/completion tokens & estimated USD cost",
        ),
        SlashCommandDef::builtin(
            "/usage",
            "context",
            "/usage",
            "Show session quota, turns, and context utilization",
        ),
        SlashCommandDef::builtin(
            "/btw",
            "context",
            "/btw <question>",
            "Ask a quick side-question without polluting main history",
        ),
        SlashCommandDef::builtin(
            "/add-dir",
            "context",
            "/add-dir <path>",
            "Add an additional allowed directory outside workspace root",
        ),
        SlashCommandDef::builtin(
            "/mention",
            "context",
            "/mention <@path[#L10-L45]>",
            "Attach a file or exact line range into context",
        ),
        // 3. Model, Provider & Style
        SlashCommandDef::builtin(
            "/model",
            "model",
            "/model [id | add <provider> <model_id> [url] [env]]",
            "Open Model Registry modal, switch active model, or register a new model",
        ),
        SlashCommandDef::builtin(
            "/connect",
            "model",
            "/connect <provider> [api_key_env]",
            "Connect/register an LLM provider env credential safely",
        ),
        SlashCommandDef::builtin(
            "/effort",
            "model",
            "/effort <low|medium|high|max>",
            "Set model reasoning effort & output token budget",
        ),
        SlashCommandDef::builtin(
            "/output-style",
            "model",
            "/output-style <concise|standard|explanatory|patch-only>",
            "Switch assistant response verbosity/format",
        ),
        // 4. Permissions, Sandbox & Guardian
        SlashCommandDef::builtin(
            "/permissions",
            "security",
            "/permissions [policy|reset]",
            "Open interactive Approval × Sandbox permissions modal or reset approvals",
        ),
        SlashCommandDef::builtin(
            "/approvals",
            "security",
            "/approvals <on-request|auto-edit|dont-ask|never>",
            "Alias for /permissions — set tool approval policy",
        ),
        SlashCommandDef::builtin(
            "/sandbox",
            "security",
            "/sandbox <read-only|workspace-write|full-access> [net=on|off]",
            "Switch OS sandbox capability boundary",
        ),
        SlashCommandDef::builtin(
            "/guardian",
            "security",
            "/guardian [status|on|off]",
            "Inspect or toggle Rago Guardian (PII mask, Canary, Injection defense)",
        ),
        // 5. Configuration & Diagnostics
        SlashCommandDef::builtin(
            "/config",
            "config",
            "/config [set <key> <value> | save]",
            "Open interactive 4-layer Settings modal or update a config key",
        ),
        SlashCommandDef::builtin(
            "/debug-config",
            "config",
            "/debug-config",
            "Display effective config values & which layer overrode each key",
        ),
        SlashCommandDef::builtin(
            "/doctor",
            "config",
            "/doctor",
            "Run environment health diagnostics (sandbox, keys, MCP, AGENTS.md)",
        ),
        SlashCommandDef::builtin(
            "/status",
            "config",
            "/status",
            "Display active session, modes, model, sandbox, and usage summary",
        ),
        SlashCommandDef::builtin(
            "/statusline",
            "config",
            "/statusline [on|off]",
            "Toggle bottom telemetry status bar visibility",
        ),
        SlashCommandDef::builtin(
            "/theme",
            "config",
            "/theme <dark|light|high-contrast>",
            "Switch TUI visual color theme",
        ),
        SlashCommandDef::builtin(
            "/vim",
            "config",
            "/vim",
            "Toggle Vim Normal/Insert keybindings in prompt composer",
        ),
        SlashCommandDef::builtin(
            "/keymap",
            "config",
            "/keymap <emacs|vim>",
            "Switch composer keymap mode",
        ),
        SlashCommandDef::builtin(
            "/details",
            "config",
            "/details",
            "Toggle verbose tool arguments & payload details in inspector",
        ),
        // 6. Coding Workflow & Quality
        SlashCommandDef::builtin(
            "/plan",
            "workflow",
            "/plan [goal]",
            "Switch to Read-Only PLAN workflow mode (optional goal)",
        ),
        SlashCommandDef::builtin(
            "/mode",
            "workflow",
            "/mode <plan|build|review|ask>",
            "Switch workflow mode (shortcut: Shift+Tab)",
        ),
        SlashCommandDef::builtin(
            "/diff",
            "workflow",
            "/diff",
            "Toggle full-screen colored Unified Diff Viewer",
        ),
        SlashCommandDef::builtin(
            "/review",
            "workflow",
            "/review",
            "Switch to REVIEW mode and audit pending diffs for bugs",
        ),
        SlashCommandDef::builtin(
            "/security-review",
            "workflow",
            "/security-review",
            "Run security & OWASP/PII audit on current changes",
        ),
        SlashCommandDef::builtin(
            "/todos",
            "workflow",
            "/todos [add <text> | done <idx> | clear]",
            "Manage live development TODO checklist in session",
        ),
        SlashCommandDef::builtin(
            "/init",
            "workflow",
            "/init",
            "Generate starter AGENTS.md repository instructions file",
        ),
        SlashCommandDef::builtin(
            "/memory",
            "workflow",
            "/memory [show|reload]",
            "Inspect or reload project AGENTS.md memory",
        ),
        // 7. Multi-Agent, MCP, Skills & Hooks
        SlashCommandDef::builtin(
            "/agents",
            "ecosystem",
            "/agents",
            "Focus active sub-agents & Team/Swarm/StateGraph tree",
        ),
        SlashCommandDef::builtin(
            "/tools",
            "ecosystem",
            "/tools",
            "Focus collapsible tool call inspector",
        ),
        SlashCommandDef::builtin(
            "/collab",
            "ecosystem",
            "/collab [on|off]",
            "Toggle multi-agent Team/Swarm collaboration indicator",
        ),
        SlashCommandDef::builtin(
            "/mcp",
            "ecosystem",
            "/mcp [list|add <name> <endpoint>|enable <name>|disable <name>|reload]",
            "Manage MCP server connections",
        ),
        SlashCommandDef::builtin(
            "/skills",
            "ecosystem",
            "/skills [list|reload]",
            "List or reload SKILL.md progressive-disclosure skills",
        ),
        SlashCommandDef::builtin(
            "/hooks",
            "ecosystem",
            "/hooks",
            "Inspect configured lifecycle hooks (PreToolUse/PostToolUse/OnStop)",
        ),
        // 8. Background Jobs & External Editor
        SlashCommandDef::builtin(
            "/ps",
            "shell",
            "/ps [kill <job_id>]",
            "List active background shell jobs or kill a running job",
        ),
        SlashCommandDef::builtin(
            "/editor",
            "shell",
            "/editor",
            "Compose a long prompt in system $EDITOR",
        ),
        // 9. Help
        SlashCommandDef::builtin(
            "/setup",
            "model",
            "/setup",
            "Open interactive Provider Setup Wizard (OpenAI, Ollama, OpenRouter, DeepSeek, vLLM)",
        ),
        SlashCommandDef::builtin(
            "/help",
            "help",
            "/help [category]",
            "Show keyboard shortcuts and full slash command reference",
        ),
    ]
}

#[derive(Debug, Deserialize)]
struct CustomCommandFile {
    name: String,
    #[serde(default = "default_custom_desc")]
    description: String,
    prompt: String,
}

fn default_custom_desc() -> String {
    "Custom project slash command".to_string()
}

/// Discovers user-defined custom slash commands from `<project>/.rago/commands/*.toml`.
pub fn load_custom_commands(project_root: &Path) -> Vec<SlashCommandDef> {
    let dir = project_root.join(".rago/commands");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut loaded = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = toml::from_str::<CustomCommandFile>(&raw)
        {
            let name = if parsed.name.starts_with('/') {
                parsed.name
            } else {
                format!("/{}", parsed.name)
            };
            loaded.push(SlashCommandDef {
                usage: format!("{name} [args]"),
                name,
                category: "custom".to_string(),
                description: parsed.description,
                custom_prompt_template: Some(parsed.prompt),
            });
        }
    }
    loaded.sort_by(|a, b| a.name.cmp(&b.name));
    loaded
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    // Special non-slash shell trigger (`!git status`)
    InlineShell(String),
    // Session & Rewind
    New(Option<String>),
    Clear,
    Sessions,
    Resume(Option<String>),
    Fork(Option<String>),
    Rewind(Option<String>),
    Export(Option<String>),
    Quit,
    // Context & Token
    Context,
    Compact(Option<String>),
    Cost,
    Usage,
    Btw(String),
    AddDir(String),
    Mention(String),
    // Model & Style
    SetupOpen,
    ModelOpen,
    ModelSelect(String),
    ModelAdd {
        provider: String,
        model_id: String,
        base_url: Option<String>,
        api_key_env: Option<String>,
    },
    Connect {
        provider: String,
        api_key_env: Option<String>,
    },
    Effort(String),
    OutputStyle(String),
    // Permissions & Security
    PermissionsOpen,
    PermissionsReset,
    ApprovalPolicySet(String),
    SandboxSet {
        mode: String,
        network: Option<bool>,
    },
    Guardian(Option<String>),
    // Config & Diagnostics
    ConfigOpen,
    ConfigSet {
        key: String,
        value: String,
    },
    ConfigSave,
    DebugConfig,
    Doctor,
    Status,
    Statusline(Option<bool>),
    Theme(String),
    ToggleVim,
    Keymap(String),
    ToggleDetails,
    // Coding Workflow
    Plan(Option<String>),
    Mode(String),
    Diff,
    Review,
    SecurityReview,
    Todos {
        subcmd: Option<String>,
        rest: String,
    },
    Init,
    InitWizard,
    Memory(Option<String>),
    // Ecosystem
    Agents,
    Tools,
    Collab(Option<bool>),
    Mcp {
        subcmd: String,
        args: Vec<String>,
    },
    Skills(Option<String>),
    Hooks,
    // Shell/Jobs/Editor
    Ps(Option<String>),
    Editor,
    // Help & Custom
    Help(Option<String>),
    Custom {
        name: String,
        args: String,
    },
    Unknown(String),
}

pub fn parse_command(raw: &str, custom_commands: &[SlashCommandDef]) -> Option<ParsedCommand> {
    let trimmed = raw.trim();
    if let Some(shell_cmd) = trimmed.strip_prefix('!') {
        let cmd = shell_cmd.trim();
        if !cmd.is_empty() {
            return Some(ParsedCommand::InlineShell(cmd.to_string()));
        }
        return None;
    }
    if !trimmed.starts_with('/') {
        return None;
    }

    let mut split = trimmed.splitn(2, char::is_whitespace);
    let head = split.next()?.to_ascii_lowercase();
    let rest = split.next().unwrap_or("").trim();
    let args: Vec<&str> = rest.split_whitespace().collect();

    if custom_commands.iter().any(|c| c.name == head) {
        return Some(ParsedCommand::Custom {
            name: head,
            args: rest.to_string(),
        });
    }

    let parsed = match head.as_str() {
        "/new" => ParsedCommand::New((!rest.is_empty()).then(|| rest.to_string())),
        "/clear" => ParsedCommand::Clear,
        "/sessions" => ParsedCommand::Sessions,
        "/resume" => ParsedCommand::Resume(args.first().map(|s| (*s).to_string())),
        "/fork" => ParsedCommand::Fork((!rest.is_empty()).then(|| rest.to_string())),
        "/rewind" | "/undo" => ParsedCommand::Rewind(args.first().map(|s| (*s).to_string())),
        "/export" => ParsedCommand::Export(args.first().map(|s| (*s).to_string())),
        "/quit" | "/exit" | "/q" => ParsedCommand::Quit,

        "/context" => ParsedCommand::Context,
        "/compact" | "/summarize" => {
            ParsedCommand::Compact((!rest.is_empty()).then(|| rest.to_string()))
        }
        "/cost" => ParsedCommand::Cost,
        "/usage" => ParsedCommand::Usage,
        "/btw" => ParsedCommand::Btw(rest.to_string()),
        "/add-dir" => ParsedCommand::AddDir(rest.to_string()),
        "/mention" => ParsedCommand::Mention(rest.to_string()),

        "/model" | "/models" => match args.as_slice() {
            [] => ParsedCommand::ModelOpen,
            ["add", provider, model_id, tail @ ..] => ParsedCommand::ModelAdd {
                provider: (*provider).to_string(),
                model_id: (*model_id).to_string(),
                base_url: tail.first().map(|s| (*s).to_string()),
                api_key_env: tail.get(1).map(|s| (*s).to_string()),
            },
            [target, ..] => ParsedCommand::ModelSelect((*target).to_string()),
        },
        "/connect" => ParsedCommand::Connect {
            provider: args.first().copied().unwrap_or_default().to_string(),
            api_key_env: args.get(1).map(|s| (*s).to_string()),
        },
        "/effort" => ParsedCommand::Effort(args.first().copied().unwrap_or_default().to_string()),
        "/output-style" => {
            ParsedCommand::OutputStyle(args.first().copied().unwrap_or_default().to_string())
        }

        "/permissions" | "/approvals" => match args.as_slice() {
            [] => ParsedCommand::PermissionsOpen,
            ["reset"] => ParsedCommand::PermissionsReset,
            [policy, ..] => ParsedCommand::ApprovalPolicySet((*policy).to_string()),
        },
        "/sandbox" => {
            let mode = args.first().copied().unwrap_or_default().to_string();
            let network = args.iter().find_map(|a| {
                if a.eq_ignore_ascii_case("net=on") || a.eq_ignore_ascii_case("network=true") {
                    Some(true)
                } else if a.eq_ignore_ascii_case("net=off")
                    || a.eq_ignore_ascii_case("network=false")
                {
                    Some(false)
                } else {
                    None
                }
            });
            ParsedCommand::SandboxSet { mode, network }
        }
        "/guardian" => ParsedCommand::Guardian(args.first().map(|s| (*s).to_string())),

        "/config" | "/settings" => match args.as_slice() {
            [] => ParsedCommand::ConfigOpen,
            ["save"] => ParsedCommand::ConfigSave,
            ["set", k, v, ..] => ParsedCommand::ConfigSet {
                key: (*k).to_string(),
                value: (*v).to_string(),
            },
            _ => ParsedCommand::ConfigOpen,
        },
        "/debug-config" => ParsedCommand::DebugConfig,
        "/doctor" => ParsedCommand::Doctor,
        "/status" => ParsedCommand::Status,
        "/statusline" => ParsedCommand::Statusline(args.first().and_then(|v| {
            if v.eq_ignore_ascii_case("on") || *v == "true" {
                Some(true)
            } else if v.eq_ignore_ascii_case("off") || *v == "false" {
                Some(false)
            } else {
                None
            }
        })),
        "/theme" => ParsedCommand::Theme(args.first().copied().unwrap_or_default().to_string()),
        "/vim" => ParsedCommand::ToggleVim,
        "/keymap" => ParsedCommand::Keymap(args.first().copied().unwrap_or_default().to_string()),
        "/details" => ParsedCommand::ToggleDetails,

        "/plan" => ParsedCommand::Plan((!rest.is_empty()).then(|| rest.to_string())),
        "/mode" => ParsedCommand::Mode(args.first().copied().unwrap_or_default().to_string()),
        "/diff" => ParsedCommand::Diff,
        "/review" => ParsedCommand::Review,
        "/security-review" => ParsedCommand::SecurityReview,
        "/todos" => {
            let subcmd = args.first().map(|s| (*s).to_string());
            let remainder = if args.len() > 1 {
                args[1..].join(" ")
            } else {
                String::new()
            };
            ParsedCommand::Todos {
                subcmd,
                rest: remainder,
            }
        }
        "/setup" | "/onboard" => ParsedCommand::SetupOpen,
        "/init" => match args.as_slice() {
            ["--wizard"] | ["wizard"] | ["-w"] => ParsedCommand::InitWizard,
            _ => ParsedCommand::Init,
        },
        "/memory" => ParsedCommand::Memory(args.first().map(|s| (*s).to_string())),

        "/agents" => ParsedCommand::Agents,
        "/tools" => ParsedCommand::Tools,
        "/collab" => ParsedCommand::Collab(args.first().and_then(|v| {
            if v.eq_ignore_ascii_case("on") || *v == "true" {
                Some(true)
            } else if v.eq_ignore_ascii_case("off") || *v == "false" {
                Some(false)
            } else {
                None
            }
        })),
        "/mcp" => ParsedCommand::Mcp {
            subcmd: args.first().copied().unwrap_or("list").to_string(),
            args: args.iter().skip(1).map(|s| (*s).to_string()).collect(),
        },
        "/skills" => ParsedCommand::Skills(args.first().map(|s| (*s).to_string())),
        "/hooks" => ParsedCommand::Hooks,

        "/ps" => ParsedCommand::Ps((!rest.is_empty()).then(|| rest.to_string())),
        "/editor" => ParsedCommand::Editor,
        "/help" | "/h" => ParsedCommand::Help(args.first().map(|s| (*s).to_string())),
        _ => ParsedCommand::Unknown(head),
    };
    Some(parsed)
}

#[derive(Debug, Clone, Default)]
pub struct SlashCommandPalette {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub all_commands: Vec<SlashCommandDef>,
    pub matches: Vec<SlashCommandDef>,
}

impl SlashCommandPalette {
    pub fn new(custom_commands: Vec<SlashCommandDef>) -> Self {
        let mut all = builtin_slash_commands();
        all.extend(custom_commands);
        Self {
            open: false,
            query: String::new(),
            selected: 0,
            all_commands: all,
            matches: Vec::new(),
        }
    }

    pub fn update_query(&mut self, query: &str) {
        self.query = query.to_string();
        let q = query.trim().to_ascii_lowercase();
        self.matches = self
            .all_commands
            .iter()
            .filter(|def| {
                q.is_empty()
                    || def.name.starts_with(&q)
                    || def.name.contains(&q)
                    || def.category.contains(q.trim_start_matches('/'))
                    || def.description.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        self.open = !self.matches.is_empty();
        if self.selected >= self.matches.len() {
            self.selected = 0;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    pub fn move_up(&mut self) {
        if !self.matches.is_empty() {
            self.selected = if self.selected == 0 {
                self.matches.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    pub fn move_down(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    pub fn selected_command(&self) -> Option<&SlashCommandDef> {
        self.matches.get(self.selected)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn loads_builtin_catalog_and_custom_toml_commands_and_parses_inline_shell() {
        let builtins = builtin_slash_commands();
        assert!(
            builtins.len() >= 40,
            "expected >=40 builtin commands, got {}",
            builtins.len()
        );

        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".rago/commands")).unwrap();
        std::fs::write(
            dir.path().join(".rago/commands/bench.toml"),
            "name = \"bench\"\ndescription = \"Run cargo bench\"\nprompt = \"Run benchmarks for {{args}}\"\n",
        )
        .unwrap();

        let custom = load_custom_commands(dir.path());
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].name, "/bench");

        assert_eq!(
            parse_command("!git status -sb", &custom),
            Some(ParsedCommand::InlineShell("git status -sb".to_string()))
        );
        assert_eq!(
            parse_command("/bench rago-guardian", &custom),
            Some(ParsedCommand::Custom {
                name: "/bench".to_string(),
                args: "rago-guardian".to_string(),
            })
        );
    }
}
