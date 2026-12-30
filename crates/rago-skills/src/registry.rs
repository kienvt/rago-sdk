use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use rago_core::{RagoError, SkillCatalog};
use rago_harness::WorkspaceJail;
use rago_security::AuditSink;

use crate::parser::{ParsedSkill, parse_skill_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillNamespace {
    Core,
    External,
}

impl SkillNamespace {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::External => "ext",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SkillPin {
    pub expected_version: Option<String>,
    pub expected_blake3: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RegisteredSkill {
    pub qualified_name: String,
    pub namespace: SkillNamespace,
    pub skill: ParsedSkill,
    pub jail: WorkspaceJail,
}

/// Registry enforcing Progressive Disclosure, `core:*` vs `ext:*` namespace isolation,
/// version/`blake3` hash pinning, and audit trail logging.
#[derive(Clone)]
pub struct SkillRegistry {
    skills: BTreeMap<String, RegisteredSkill>,
    core_short_names: std::collections::BTreeSet<String>,
    audit_sink: AuditSink,
}

impl Default for SkillRegistry {
    fn default() -> Self {
        Self::new(AuditSink::default())
    }
}

impl SkillRegistry {
    pub fn new(audit_sink: AuditSink) -> Self {
        Self {
            skills: BTreeMap::new(),
            core_short_names: std::collections::BTreeSet::new(),
            audit_sink,
        }
    }

    pub fn audit_sink(&self) -> &AuditSink {
        &self.audit_sink
    }

    /// Registers a skill directory under the given `SkillNamespace`, optionally verifying
    /// pinned version and `blake3` digest. External skills CANNOT shadow core skill names.
    pub fn register_dir(
        &mut self,
        namespace: SkillNamespace,
        dir: impl AsRef<Path>,
        pin: Option<&SkillPin>,
    ) -> Result<&RegisteredSkill, RagoError> {
        let parsed = parse_skill_dir(dir)?;
        let short_name = parsed.frontmatter.name.clone();

        if namespace == SkillNamespace::External && self.core_short_names.contains(&short_name) {
            return Err(RagoError::PolicyDenied(format!(
                "external skill '{short_name}' cannot shadow protected core skill"
            )));
        }

        if let Some(p) = pin {
            if let Some(ref expected_ver) = p.expected_version
                && parsed.frontmatter.version.as_deref() != Some(expected_ver.as_str())
            {
                return Err(RagoError::PolicyDenied(format!(
                    "skill '{short_name}' version mismatch: pinned={expected_ver}, actual={:?}",
                    parsed.frontmatter.version
                )));
            }
            if let Some(ref expected_hash) = p.expected_blake3
                && !expected_hash.eq_ignore_ascii_case(&parsed.blake3_hash)
            {
                return Err(RagoError::PolicyDenied(format!(
                    "skill '{short_name}' blake3 pin mismatch: pinned={expected_hash}, actual={}",
                    parsed.blake3_hash
                )));
            }
        }

        let qualified_name = format!("{}:{short_name}", namespace.prefix());
        let jail = WorkspaceJail::new(&parsed.root_dir)?;

        if namespace == SkillNamespace::Core {
            self.core_short_names.insert(short_name);
        }

        let entry = RegisteredSkill {
            qualified_name: qualified_name.clone(),
            namespace,
            skill: parsed,
            jail,
        };
        self.skills.insert(qualified_name.clone(), entry);
        // Safe lookup of the just-inserted entry without `.unwrap()`.
        self.skills
            .get(&qualified_name)
            .ok_or_else(|| RagoError::Internal("failed retrieving registered skill".to_string()))
    }

    /// Resolves a skill by either its qualified name (`core:foo` / `ext:bar`) or short name
    /// (preferring `core:` over `ext:` so core skills can never be shadowed).
    pub fn get(&self, name: &str) -> Option<&RegisteredSkill> {
        if let Some(exact) = self.skills.get(name) {
            return Some(exact);
        }
        let core_key = format!("core:{name}");
        if let Some(core) = self.skills.get(&core_key) {
            return Some(core);
        }
        let ext_key = format!("ext:{name}");
        self.skills.get(&ext_key)
    }

    pub fn list(&self) -> Vec<&RegisteredSkill> {
        self.skills.values().collect()
    }

    /// Generates a compact Progressive Disclosure index (`name` + `description` only)
    /// to inject into an Agent's system instructions without bloating the context window.
    pub fn progressive_disclosure_prompt(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut lines = vec![
            "Available skills (call `load_skill` to read full instructions when relevant):"
                .to_string(),
        ];
        for reg in self.skills.values() {
            let ver = reg
                .skill
                .frontmatter
                .version
                .as_deref()
                .unwrap_or("unversioned");
            lines.push(format!(
                "- {} (v{}): {}",
                reg.qualified_name, ver, reg.skill.frontmatter.description
            ));
        }
        lines.join("\n")
    }

    /// Returns a cloned `SkillRegistry` containing ONLY the skills declared in `names` (#67).
    /// Fails closed with `RagoError::InvalidSpec` if any requested skill does not exist.
    pub fn filtered_for(&self, names: &[String]) -> Result<Self, RagoError> {
        let mut filtered = Self::new(self.audit_sink.clone());
        for requested in names {
            let reg = self.get(requested).ok_or_else(|| {
                RagoError::InvalidSpec(format!(
                    "unknown skill '{requested}' declared in AgentSpec.skills"
                ))
            })?;
            if reg.namespace == SkillNamespace::Core {
                filtered
                    .core_short_names
                    .insert(reg.skill.frontmatter.name.clone());
            }
            filtered
                .skills
                .insert(reg.qualified_name.clone(), reg.clone());
        }
        Ok(filtered)
    }

    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

impl SkillCatalog for SkillRegistry {
    fn has_skill(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn prompt_summary_for(&self, allowed_names: &[String]) -> Option<String> {
        if allowed_names.is_empty() {
            return None;
        }
        let filtered = self.filtered_for(allowed_names).ok()?;
        let prompt = filtered.progressive_disclosure_prompt();
        if prompt.is_empty() {
            None
        } else {
            Some(prompt)
        }
    }
}
