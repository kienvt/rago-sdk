use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use globset::{Glob, GlobSet, GlobSetBuilder};
use rago_core::{RagoError, ToolCapability};
use serde::{Deserialize, Serialize};

/// Decision returned by `PolicyGate`. Strict precedence: `Deny > Ask > Allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow = 0,
    Ask = 1,
    Deny = 2,
}

/// Human-in-the-loop response to an `Ask` checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveSession,
    Deny,
}

/// Action descriptor evaluated by `PolicyGate`.
#[derive(Debug, Clone, Default)]
pub struct PolicyAction {
    pub tool_name: String,
    pub capabilities: Vec<ToolCapability>,
    pub target_paths: Vec<String>,
    pub command_line: Option<String>,
}

impl PolicyAction {
    /// Extracts common path/command arguments from a tool JSON payload for policy inspection.
    pub fn from_tool_call(
        tool_name: impl Into<String>,
        capabilities: Vec<ToolCapability>,
        args: &serde_json::Value,
    ) -> Self {
        let mut target_paths = Vec::new();
        let mut command_line = None;

        if let Some(obj) = args.as_object() {
            for key in [
                "path",
                "file_path",
                "target_path",
                "dir",
                "directory",
                "cwd",
            ] {
                if let Some(s) = obj.get(key).and_then(serde_json::Value::as_str)
                    && !s.is_empty()
                {
                    target_paths.push(s.to_string());
                }
            }
            if let Some(arr) = obj.get("paths").and_then(serde_json::Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        target_paths.push(s.to_string());
                    }
                }
            }
            for key in ["command", "cmd", "command_line"] {
                if let Some(s) = obj.get(key).and_then(serde_json::Value::as_str) {
                    command_line = Some(s.to_string());
                    break;
                }
            }
        }

        Self {
            tool_name: tool_name.into(),
            capabilities,
            target_paths,
            command_line,
        }
    }

    pub fn approval_cache_key(&self) -> String {
        let mut caps: Vec<String> = self.capabilities.iter().map(|c| format!("{c:?}")).collect();
        caps.sort();
        format!("{}|{}", self.tool_name, caps.join(","))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    pub decision: PolicyDecision,
    pub matched_rule_id: Option<String>,
    pub reason: String,
    pub approved_by_session_cache: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct PolicyFileRaw {
    #[serde(default = "default_decision_ask")]
    default_decision: PolicyDecision,
    #[serde(default)]
    rules: Vec<PolicyRuleRaw>,
}

fn default_decision_ask() -> PolicyDecision {
    PolicyDecision::Ask
}

#[derive(Debug, Clone, Deserialize)]
struct PolicyRuleRaw {
    id: String,
    decision: PolicyDecision,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    capabilities: Vec<ToolCapability>,
    #[serde(default)]
    path_globs: Vec<String>,
    #[serde(default)]
    command_patterns: Vec<String>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    id: String,
    decision: PolicyDecision,
    tools: Vec<String>,
    capabilities: Vec<ToolCapability>,
    path_globs: Option<GlobSet>,
    command_patterns: Vec<String>,
    reason: String,
}

impl CompiledRule {
    fn compile(raw: PolicyRuleRaw) -> Result<Self, RagoError> {
        let path_globs = if raw.path_globs.is_empty() {
            None
        } else {
            let mut builder = GlobSetBuilder::new();
            for pattern in &raw.path_globs {
                let glob = Glob::new(pattern).map_err(|e| {
                    RagoError::InvalidSpec(format!(
                        "invalid glob '{pattern}' in rule '{}': {e}",
                        raw.id
                    ))
                })?;
                builder.add(glob);
            }
            let set = builder.build().map_err(|e| {
                RagoError::InvalidSpec(format!("failed building globset for '{}': {e}", raw.id))
            })?;
            Some(set)
        };

        Ok(Self {
            id: raw.id,
            decision: raw.decision,
            tools: raw.tools,
            capabilities: raw.capabilities,
            path_globs,
            command_patterns: raw.command_patterns,
            reason: raw.reason,
        })
    }

    fn matches(&self, action: &PolicyAction) -> bool {
        if !self.tools.is_empty()
            && !self
                .tools
                .iter()
                .any(|t| t == "*" || t == &action.tool_name)
        {
            return false;
        }

        if !self.capabilities.is_empty()
            && !action
                .capabilities
                .iter()
                .any(|cap| self.capabilities.contains(cap))
        {
            return false;
        }

        if let Some(globs) = &self.path_globs {
            if action.target_paths.is_empty() {
                return false;
            }
            let any_path = action.target_paths.iter().any(|p| globs.is_match(p));
            if !any_path {
                return false;
            }
        }

        if !self.command_patterns.is_empty() {
            let Some(cmd) = &action.command_line else {
                return false;
            };
            let cmd_lower = cmd.to_lowercase();
            if !self
                .command_patterns
                .iter()
                .any(|pat| cmd_lower.contains(&pat.to_lowercase()))
            {
                return false;
            }
        }

        true
    }
}

/// Session-scoped approval cache (`[A]` Always Allow in session).
/// Strictly scoped to `Ask` decisions — NEVER overrides `Deny`.
#[derive(Debug, Default)]
pub struct SessionApprovalCache {
    approved_keys: Mutex<HashSet<String>>,
}

impl SessionApprovalCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn approve(&self, key: impl Into<String>) {
        if let Ok(mut guard) = self.approved_keys.lock() {
            guard.insert(key.into());
        }
    }

    pub fn is_approved(&self, key: &str) -> bool {
        self.approved_keys
            .lock()
            .map(|g| g.contains(key))
            .unwrap_or(false)
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.approved_keys.lock() {
            guard.clear();
        }
    }
}

/// Declarative TOML policy gate enforcing strict `Deny > Ask > Allow` precedence.
#[derive(Debug, Clone)]
pub struct PolicyGate {
    default_decision: PolicyDecision,
    rules: Vec<CompiledRule>,
}

impl Default for PolicyGate {
    fn default() -> Self {
        Self::allow_all()
    }
}

impl PolicyGate {
    pub fn allow_all() -> Self {
        Self {
            default_decision: PolicyDecision::Allow,
            rules: Vec::new(),
        }
    }

    pub fn ask_all() -> Self {
        Self {
            default_decision: PolicyDecision::Ask,
            rules: Vec::new(),
        }
    }

    pub fn from_toml_str(toml_str: &str) -> Result<Self, RagoError> {
        let raw: PolicyFileRaw = toml::from_str(toml_str)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid policy TOML: {e}")))?;
        let mut rules = Vec::with_capacity(raw.rules.len());
        for r in raw.rules {
            rules.push(CompiledRule::compile(r)?);
        }
        Ok(Self {
            default_decision: raw.default_decision,
            rules,
        })
    }

    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, RagoError> {
        let content = std::fs::read_to_string(path.as_ref())
            .map_err(|e| RagoError::InvalidSpec(format!("failed reading policy file: {e}")))?;
        Self::from_toml_str(&content)
    }

    /// Evaluates all matching rules with immutable `Deny > Ask > Allow` precedence.
    /// `SessionApprovalCache` can downgrade `Ask -> Allow`, but NEVER overrides `Deny`.
    pub fn evaluate(
        &self,
        action: &PolicyAction,
        session_cache: Option<&SessionApprovalCache>,
    ) -> PolicyEvaluation {
        let mut strongest: Option<&CompiledRule> = None;

        for rule in &self.rules {
            if rule.matches(action) {
                let replace = match strongest {
                    None => true,
                    Some(prev) => rule.decision > prev.decision,
                };
                if replace {
                    strongest = Some(rule);
                }
            }
        }

        let (mut decision, matched_rule_id, reason) = match strongest {
            Some(rule) => (
                rule.decision,
                Some(rule.id.clone()),
                if rule.reason.is_empty() {
                    format!("matched rule '{}'", rule.id)
                } else {
                    rule.reason.clone()
                },
            ),
            None => (
                self.default_decision,
                None,
                "default policy decision".to_string(),
            ),
        };

        let mut approved_by_session_cache = false;
        if decision == PolicyDecision::Ask
            && let Some(cache) = session_cache
            && cache.is_approved(&action.approval_cache_key())
        {
            decision = PolicyDecision::Allow;
            approved_by_session_cache = true;
        }

        PolicyEvaluation {
            decision,
            matched_rule_id,
            reason,
            approved_by_session_cache,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_POLICY: &str = r#"
default_decision = "ask"

[[rules]]
id = "allow-all-reads"
decision = "allow"
capabilities = ["read_fs"]
path_globs = ["**/*"]
reason = "general read allowed"

[[rules]]
id = "deny-env-and-ssh"
decision = "deny"
capabilities = ["read_fs", "write_fs"]
path_globs = ["**/.env", "**/.ssh/**"]
reason = "secret files blocked"

[[rules]]
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
path_globs = ["**/*"]
reason = "writes need confirmation"

[[rules]]
id = "deny-rm-rf"
decision = "deny"
capabilities = ["exec_shell"]
command_patterns = ["rm -rf /", "mkfs"]
reason = "destructive shell denied"
"#;

    #[test]
    fn deny_always_overrides_allow_and_session_cache() {
        let gate = PolicyGate::from_toml_str(SAMPLE_POLICY).unwrap();
        let cache = SessionApprovalCache::new();

        // Reading normal file -> Allow
        let ok_read = PolicyAction::from_tool_call(
            "read_file",
            vec![ToolCapability::ReadFs],
            &json!({"path": "src/main.rs"}),
        );
        assert_eq!(
            gate.evaluate(&ok_read, Some(&cache)).decision,
            PolicyDecision::Allow
        );

        // Even if someone caches read_file key, reading .env MUST remain Deny!
        let env_read = PolicyAction::from_tool_call(
            "read_file",
            vec![ToolCapability::ReadFs],
            &json!({"path": "project/.env"}),
        );
        cache.approve(env_read.approval_cache_key());
        let eval = gate.evaluate(&env_read, Some(&cache));
        assert_eq!(eval.decision, PolicyDecision::Deny);
        assert_eq!(eval.matched_rule_id.as_deref(), Some("deny-env-and-ssh"));
        assert!(!eval.approved_by_session_cache);
    }

    #[test]
    fn session_cache_approves_ask_rules_cleanly() {
        let gate = PolicyGate::from_toml_str(SAMPLE_POLICY).unwrap();
        let cache = SessionApprovalCache::new();
        let write = PolicyAction::from_tool_call(
            "write_file",
            vec![ToolCapability::WriteFs],
            &json!({"path": "src/lib.rs"}),
        );

        assert_eq!(
            gate.evaluate(&write, Some(&cache)).decision,
            PolicyDecision::Ask
        );

        cache.approve(write.approval_cache_key());
        let eval = gate.evaluate(&write, Some(&cache));
        assert_eq!(eval.decision, PolicyDecision::Allow);
        assert!(eval.approved_by_session_cache);

        // Writing .ssh/id_rsa MUST still be Deny despite write_file being cached!
        let ssh_write = PolicyAction::from_tool_call(
            "write_file",
            vec![ToolCapability::WriteFs],
            &json!({"path": "/home/user/.ssh/id_rsa"}),
        );
        assert_eq!(
            gate.evaluate(&ssh_write, Some(&cache)).decision,
            PolicyDecision::Deny
        );
    }

    #[test]
    fn command_pattern_matching_blocks_destructive_shell() {
        let gate = PolicyGate::from_toml_str(SAMPLE_POLICY).unwrap();
        let bad = PolicyAction::from_tool_call(
            "exec_command",
            vec![ToolCapability::ExecShell],
            &json!({"command": "echo hi && RM -RF /"}),
        );
        assert_eq!(gate.evaluate(&bad, None).decision, PolicyDecision::Deny);

        let normal = PolicyAction::from_tool_call(
            "exec_command",
            vec![ToolCapability::ExecShell],
            &json!({"command": "cargo test"}),
        );
        assert_eq!(gate.evaluate(&normal, None).decision, PolicyDecision::Ask);
    }

    #[test]
    fn invalid_toml_and_invalid_glob_return_error() {
        assert!(PolicyGate::from_toml_str("not valid = [toml").is_err());
        let bad_glob = r#"
[[rules]]
id = "broken"
decision = "deny"
path_globs = ["[unclosed"]
"#;
        assert!(PolicyGate::from_toml_str(bad_glob).is_err());
    }
}
