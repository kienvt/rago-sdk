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

/// Tenant/subject/session scoping for `SessionApprovalCache` (prevents cross-tenant/cross-session
/// approval leakage when a `SecurityGuard` is shared across multiple runs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalScope {
    pub tenant_id: String,
    pub subject_id: Option<String>,
    pub session_id: String,
}

/// Action descriptor evaluated by `PolicyGate`.
#[derive(Debug, Clone, Default)]
pub struct PolicyAction {
    pub tool_name: String,
    pub capabilities: Vec<ToolCapability>,
    pub target_paths: Vec<String>,
    pub command_line: Option<String>,
    pub scope: Option<ApprovalScope>,
}

/// Lexically normalizes a file path before policy glob evaluation so `./secrets/a`,
/// `foo/../secrets/a`, `secrets//a`, or `.\secrets\a` cannot bypass `secrets/**` rules.
pub fn normalize_policy_path(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let is_abs = unified.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for comp in unified.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if let Some(last) = stack.last()
                    && *last != ".."
                {
                    stack.pop();
                } else if !is_abs {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    if is_abs {
        format!("/{}", stack.join("/"))
    } else if stack.is_empty() {
        ".".to_string()
    } else {
        stack.join("/")
    }
}

/// Result of splitting a shell command line into individual command segments (quote-aware).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShellSegments {
    pub segments: Vec<String>,
    pub has_command_substitution: bool,
    pub has_redirection: bool,
}

/// Splits a shell command into individual simple command segments across `;`, `&&`, `||`, `|`,
/// `&`, and newlines while respecting single/double quotes and detecting `$(...)` / backtick
/// command substitutions and shell I/O redirections (`>`, `>>`, `<`, `<<`, `2>`, `&>`).
pub fn split_shell_segments(cmd: &str) -> ParsedShellSegments {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut has_substitution = false;
    let mut has_redirection = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            cur.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            cur.push(ch);
            cur.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '"' {
            in_double = !in_double;
            cur.push(ch);
            i += 1;
            continue;
        }
        if !in_double && ch == '\'' {
            in_single = true;
            cur.push(ch);
            i += 1;
            continue;
        }

        // Detect command substitution `$(...)` or backticks (active outside single quotes).
        if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
            has_substitution = true;
            // Extract inner content as an additional inspectable segment so Deny/Ask rules catch it.
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut inner = String::new();
            while j < chars.len() && depth > 0 {
                if chars[j] == '(' {
                    depth += 1;
                    inner.push(chars[j]);
                } else if chars[j] == ')' {
                    depth -= 1;
                    if depth > 0 {
                        inner.push(chars[j]);
                    }
                } else {
                    inner.push(chars[j]);
                }
                j += 1;
            }
            let inner_parsed = split_shell_segments(&inner);
            segments.extend(inner_parsed.segments);
            cur.push_str("$(");
            cur.push_str(&inner);
            if depth == 0 {
                cur.push(')');
            }
            i = j;
            continue;
        }
        if ch == '`' {
            has_substitution = true;
            let mut j = i + 1;
            let mut inner = String::new();
            while j < chars.len() && chars[j] != '`' {
                inner.push(chars[j]);
                j += 1;
            }
            let inner_parsed = split_shell_segments(&inner);
            segments.extend(inner_parsed.segments);
            cur.push('`');
            cur.push_str(&inner);
            if j < chars.len() {
                cur.push('`');
                j += 1;
            }
            i = j;
            continue;
        }

        if !in_double {
            if matches!(ch, '>' | '<') {
                has_redirection = true;
            }
            if matches!(ch, ';' | '\n') {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                cur.clear();
                i += 1;
                continue;
            }
            if matches!(ch, '&' | '|') {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                cur.clear();
                if i + 1 < chars.len() && chars[i + 1] == ch {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
        }

        cur.push(ch);
        i += 1;
    }

    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }

    ParsedShellSegments {
        segments,
        has_command_substitution: has_substitution,
        has_redirection,
    }
}

fn command_segment_matches_pattern(segment: &str, pattern: &str) -> bool {
    let seg = segment.trim();
    let pat = pattern.trim();
    if seg.is_empty() || pat.is_empty() {
        return false;
    }
    let seg_lower = seg.to_lowercase();
    let pat_lower = pat.to_lowercase();
    if seg_lower == pat_lower {
        return true;
    }
    if let Some(rest) = seg_lower.strip_prefix(&pat_lower) {
        return rest.starts_with(char::is_whitespace)
            || rest.starts_with('/')
            || rest.starts_with('=');
    }
    false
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
            scope: None,
        }
    }

    pub fn with_scope(mut self, scope: ApprovalScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Computes a tenant-, subject-, session-, and target/command-scoped approval cache key
    /// so approving `exec_command("ls")` for user A in session 1 NEVER unlocks other commands,
    /// sessions, subjects, or tenants.
    pub fn approval_cache_key(&self) -> String {
        let mut caps: Vec<String> = self.capabilities.iter().map(|c| format!("{c:?}")).collect();
        caps.sort();

        let (tenant, subject, session) = match &self.scope {
            Some(s) => (
                s.tenant_id.as_str(),
                s.subject_id.as_deref().unwrap_or(""),
                s.session_id.as_str(),
            ),
            None => ("", "", ""),
        };

        let mut normalized_paths: Vec<String> = self
            .target_paths
            .iter()
            .map(|p| normalize_policy_path(p))
            .collect();
        normalized_paths.sort();

        let mut hasher = blake3::Hasher::new();
        hasher.update(tenant.as_bytes());
        hasher.update(&[0]);
        hasher.update(subject.as_bytes());
        hasher.update(&[0]);
        hasher.update(session.as_bytes());
        hasher.update(&[0]);
        hasher.update(self.tool_name.as_bytes());
        hasher.update(&[0]);
        hasher.update(caps.join(",").as_bytes());
        hasher.update(&[0]);
        hasher.update(normalized_paths.join("\x1f").as_bytes());
        hasher.update(&[0]);
        if let Some(cmd) = &self.command_line {
            hasher.update(cmd.trim().as_bytes());
        }

        format!(
            "{}:{}:{}|{}",
            tenant,
            session,
            self.tool_name,
            hasher.finalize().to_hex()
        )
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
            let path_matched = match self.decision {
                PolicyDecision::Allow => {
                    // S22: Allow MUST evaluate ONLY the normalized path (never raw `public/../secrets/a`)
                    // and EVERY target path in the action must satisfy the allowlist.
                    action
                        .target_paths
                        .iter()
                        .all(|p| globs.is_match(normalize_policy_path(p)))
                }
                PolicyDecision::Deny | PolicyDecision::Ask => {
                    // Deny/Ask stays fail-safe: triggers if ANY path (normalized or raw) matches.
                    action.target_paths.iter().any(|p| {
                        let norm = normalize_policy_path(p);
                        globs.is_match(&norm) || globs.is_match(p)
                    })
                }
            };
            if !path_matched {
                return false;
            }
        }

        if !self.command_patterns.is_empty() {
            let Some(cmd) = &action.command_line else {
                return false;
            };
            let parsed = split_shell_segments(cmd);
            if parsed.segments.is_empty() {
                return false;
            }
            match self.decision {
                PolicyDecision::Allow => {
                    // S13 + S22: An Allow rule MUST match EVERY parsed command segment by exact
                    // command/prefix token AND refuse command substitutions (`$(...)` / backticks)
                    // AND shell I/O redirections (`>`, `>>`, `<`, `2>`, `&>`).
                    if parsed.has_command_substitution || parsed.has_redirection {
                        return false;
                    }
                    let all_allowed = parsed.segments.iter().all(|seg| {
                        self.command_patterns
                            .iter()
                            .any(|pat| command_segment_matches_pattern(seg, pat))
                    });
                    if !all_allowed {
                        return false;
                    }
                }
                PolicyDecision::Deny | PolicyDecision::Ask => {
                    // Deny/Ask triggers if ANY parsed segment (including inside `$(...)`/backticks)
                    // matches a pattern by token prefix or whole substring.
                    let any_matched = parsed.segments.iter().any(|seg| {
                        let seg_lower = seg.to_lowercase();
                        self.command_patterns.iter().any(|pat| {
                            command_segment_matches_pattern(seg, pat)
                                || seg_lower.contains(&pat.to_lowercase())
                        })
                    });
                    if !any_matched {
                        return false;
                    }
                }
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
