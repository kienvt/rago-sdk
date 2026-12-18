use std::path::Path;

use rago::default_os_sandbox;

use crate::settings::LoadedSettings;

#[derive(Debug, Clone)]
pub struct DiagnosticCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Runs `/doctor` and `rago doctor` health checks without ever printing secret values.
pub fn run_diagnostics(loaded: &LoadedSettings, workspace_root: &Path) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // 1. Workspace accessibility
    let ws_ok = workspace_root.exists() && workspace_root.is_dir();
    checks.push(DiagnosticCheck {
        name: "Workspace Root".to_string(),
        ok: ws_ok,
        detail: workspace_root.display().to_string(),
    });

    // 2. OS Sandbox backend
    let sandbox = default_os_sandbox();
    checks.push(DiagnosticCheck {
        name: "OS Sandbox Backend".to_string(),
        ok: true,
        detail: format!(
            "{} (mode: {}, network: {})",
            sandbox.backend_name(),
            loaded.settings.modes.sandbox_mode.label(),
            loaded.settings.modes.network_access
        ),
    });

    // 3. Project instructions (`AGENTS.md`)
    let agents_md = workspace_root.join("AGENTS.md");
    checks.push(DiagnosticCheck {
        name: "Project Memory (AGENTS.md)".to_string(),
        ok: agents_md.exists(),
        detail: if agents_md.exists() {
            "found (run /memory to inspect)".to_string()
        } else {
            "not found (run /init to generate)".to_string()
        },
    });

    // 4. Provider API key environment presence (NEVER prints actual value!)
    let provider = &loaded.settings.model.provider;
    let key_env = if provider == "openai" {
        "OPENAI_API_KEY"
    } else {
        "RAGO_API_KEY"
    };
    let present = std::env::var(key_env).is_ok_and(|v| !v.trim().is_empty());
    checks.push(DiagnosticCheck {
        name: format!("Credential Env ({key_env})"),
        ok: present || provider == "openai-compat",
        detail: if present {
            "configured (value redacted)".to_string()
        } else if provider == "openai-compat" {
            "optional for local openai-compat endpoint".to_string()
        } else {
            format!("not set (export {key_env}=... or use /model for local Ollama/vLLM)")
        },
    });

    // 5. Guardian Defense status
    checks.push(DiagnosticCheck {
        name: "Guardian Streaming Defense".to_string(),
        ok: loaded.settings.guardian.enabled,
        detail: format!(
            "enabled={}, mask_pii={}, canary={}",
            loaded.settings.guardian.enabled,
            loaded.settings.guardian.mask_pii,
            loaded.settings.guardian.canary
        ),
    });

    // 6. MCP Servers configured
    let enabled_mcp = loaded
        .settings
        .mcp_servers
        .values()
        .filter(|s| s.enabled)
        .count();
    checks.push(DiagnosticCheck {
        name: "MCP Servers".to_string(),
        ok: true,
        detail: format!(
            "{enabled_mcp}/{} enabled (manage via /mcp)",
            loaded.settings.mcp_servers.len()
        ),
    });

    checks
}

pub fn format_diagnostics(checks: &[DiagnosticCheck]) -> String {
    let mut lines = vec!["=== Rago Doctor Diagnostics ===".to_string()];
    for c in checks {
        let icon = if c.ok { "✓" } else { "⚠" };
        lines.push(format!("  {icon} {:<28} : {}", c.name, c.detail));
    }
    lines.join("\n")
}
