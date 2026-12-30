use std::path::Path;

use rago_core::{AgentSpec, HookRegistry, RagoError, SkillCatalog};
use rago_provider::ProviderRegistry;

use crate::runtime::{Agent, ToolRegistry};

/// Builds `Agent` instances from declarative `AgentSpec` (YAML, JSON, or database rows).
pub struct AgentFactory;

impl AgentFactory {
    pub fn from_spec(
        spec: AgentSpec,
        providers: &ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
    ) -> Result<Agent, RagoError> {
        Self::build_from_spec(spec, providers, tools, hooks, None)
    }

    /// Builds an `Agent` from `AgentSpec`, validating every declared skill in `spec.skills`
    /// against `skills` and injecting their Progressive Disclosure summary into instructions (#67).
    pub fn from_spec_with_skills(
        spec: AgentSpec,
        providers: &ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
        skills: &dyn SkillCatalog,
    ) -> Result<Agent, RagoError> {
        Self::build_from_spec(spec, providers, tools, hooks, Some(skills))
    }

    fn build_from_spec(
        mut spec: AgentSpec,
        providers: &ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
        skills: Option<&dyn SkillCatalog>,
    ) -> Result<Agent, RagoError> {
        spec.validate()?;
        if !spec.skills.is_empty() {
            let catalog = skills.ok_or_else(|| {
                RagoError::InvalidSpec(format!(
                    "AgentSpec '{}' declares skills {:?} but no SkillCatalog was provided",
                    spec.id, spec.skills
                ))
            })?;
            for skill_name in &spec.skills {
                if !catalog.has_skill(skill_name) {
                    return Err(RagoError::InvalidSpec(format!(
                        "unknown skill '{skill_name}' declared in AgentSpec '{}'",
                        spec.id
                    )));
                }
            }
            if let Some(summary) = catalog.prompt_summary_for(&spec.skills) {
                if !spec.instructions.is_empty() {
                    spec.instructions.push_str("\n\n");
                }
                spec.instructions.push_str(&summary);
            }
        }
        let filtered_tools = tools.filter_for_spec(&spec)?;
        let model = providers.resolve_model(&spec.model)?;
        Ok(
            Agent::new(spec, model, filtered_tools, hooks)
                .with_provider_registry(providers.clone()),
        )
    }

    pub fn from_yaml_str(
        yaml: &str,
        providers: &ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
    ) -> Result<Agent, RagoError> {
        let spec = AgentSpec::from_yaml_str(yaml)?;
        Self::from_spec(spec, providers, tools, hooks)
    }

    pub fn from_yaml_file(
        path: impl AsRef<Path>,
        providers: &ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
    ) -> Result<Agent, RagoError> {
        let spec = AgentSpec::from_yaml_file(path)?;
        Self::from_spec(spec, providers, tools, hooks)
    }
}
