use std::path::Path;

use rago_core::{AgentSpec, HookRegistry, RagoError};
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
        spec.validate()?;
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
