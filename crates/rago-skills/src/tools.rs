use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    AuditRecord, RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition,
    ToolOutput,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::registry::{SkillNamespace, SkillRegistry};

fn schema_value<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T))
        .unwrap_or_else(|_| json!({"type": "object", "properties": {}}))
}

#[derive(Deserialize, JsonSchema)]
struct LoadSkillArgs {
    /// Qualified (`core:name` or `ext:name`) or short name of the skill to load.
    name: String,
}

/// Progressive Disclosure meta-tool: loads a skill's full Markdown instructions and records its
/// `blake3` hash & version into `AuditSink`.
pub struct LoadSkillTool(pub Arc<SkillRegistry>);

#[async_trait]
impl Tool for LoadSkillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "load_skill".to_string(),
            description:
                "Load the full SKILL.md instructions and resource index for a registered skill."
                    .to_string(),
            parameters_schema: schema_value::<LoadSkillArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: LoadSkillArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "load_skill".to_string(),
                reason: e.to_string(),
            })?;

        let reg = self
            .0
            .get(&parsed.name)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: "load_skill".to_string(),
                reason: format!("skill '{}' not found", parsed.name),
            })?;

        // Emit tamper-traceable audit record with version & blake3 digest.
        let mut audit = AuditRecord::new(
            &ctx.tenant_id,
            &ctx.run_id,
            "rago-skills",
            format!("load_skill:{}", reg.qualified_name),
            "loaded",
        );
        audit
            .details
            .insert("blake3_hash".to_string(), json!(reg.skill.blake3_hash));
        audit
            .details
            .insert("version".to_string(), json!(reg.skill.frontmatter.version));
        audit
            .details
            .insert("namespace".to_string(), json!(reg.namespace.prefix()));
        self.0.audit_sink().emit(&audit).await?;

        let payload = json!({
            "skill": reg.qualified_name,
            "version": reg.skill.frontmatter.version,
            "blake3_hash": reg.skill.blake3_hash,
            "resources": reg.skill.resources,
            "instructions": reg.skill.body,
        });

        let mut out = ToolOutput::ok(serde_json::to_string_pretty(&payload)?);
        if reg.namespace == SkillNamespace::External {
            out.taint = TaintLevel::External;
        }
        Ok(out)
    }
}

#[derive(Deserialize, JsonSchema)]
struct ReadSkillResourceArgs {
    /// Skill name (`core:name`, `ext:name`, or short name).
    name: String,
    /// Relative path inside the skill directory (e.g. `references/guide.md` or `scripts/check.sh`).
    relative_path: String,
}

/// Progressive Disclosure meta-tool: reads a bundled resource file strictly jailed inside the skill directory.
pub struct ReadSkillResourceTool(pub Arc<SkillRegistry>);

#[async_trait]
impl Tool for ReadSkillResourceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read_skill_resource".to_string(),
            description:
                "Read a bundled reference or script file inside a registered skill's directory."
                    .to_string(),
            parameters_schema: schema_value::<ReadSkillResourceArgs>(),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: ReadSkillResourceArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "read_skill_resource".to_string(),
                reason: e.to_string(),
            })?;

        let reg = self
            .0
            .get(&parsed.name)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: "read_skill_resource".to_string(),
                reason: format!("skill '{}' not found", parsed.name),
            })?;

        let target = reg.jail.resolve_existing(&parsed.relative_path)?;
        let content =
            tokio::fs::read_to_string(&target)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: "read_skill_resource".to_string(),
                    reason: format!("failed reading resource '{}': {e}", parsed.relative_path),
                })?;

        let mut audit = AuditRecord::new(
            &ctx.tenant_id,
            &ctx.run_id,
            "rago-skills",
            format!("read_skill_resource:{}", reg.qualified_name),
            "ok",
        );
        audit
            .details
            .insert("resource".to_string(), json!(parsed.relative_path));
        audit
            .details
            .insert("blake3_hash".to_string(), json!(reg.skill.blake3_hash));
        self.0.audit_sink().emit(&audit).await?;

        let mut out = ToolOutput::ok(content);
        if reg.namespace == SkillNamespace::External {
            out.taint = TaintLevel::External;
        }
        Ok(out)
    }
}

/// Returns both Progressive Disclosure skill meta-tools (`load_skill`, `read_skill_resource`).
pub fn skill_meta_tools(registry: Arc<SkillRegistry>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(LoadSkillTool(Arc::clone(&registry))),
        Arc::new(ReadSkillResourceTool(registry)),
    ]
}
