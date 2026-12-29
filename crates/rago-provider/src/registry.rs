use std::collections::HashMap;
use std::sync::Arc;

use rago_core::{Model, ModelSpec, ProviderErrorCode, RagoError};

#[cfg(feature = "anthropic")]
use crate::anthropic::{AnthropicConfig, AnthropicMessagesModel};
#[cfg(feature = "gemini")]
use crate::gemini::{GeminiConfig, GeminiModel};
#[cfg(feature = "openai")]
use crate::openai::{OpenAiConfig, OpenAiResponsesModel};
#[cfg(feature = "openai-compat")]
use crate::openai_compat::{OpenAiCompatConfig, OpenAiCompatModel};

/// Factory closure that constructs a `Model` from a `ModelSpec`.
pub type ModelFactory = Arc<dyn Fn(&ModelSpec) -> Result<Arc<dyn Model>, RagoError> + Send + Sync>;

/// Multi-driver registry resolving `ModelSpec` into concrete `Arc<dyn Model>` instances.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    factories: HashMap<String, ModelFactory>,
    overrides: HashMap<String, Arc<dyn Model>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        let mut registry = Self::default();
        registry.register_builtin_drivers();
        registry
    }

    fn register_builtin_drivers(&mut self) {
        #[cfg(feature = "openai")]
        self.register_factory("openai", |spec: &ModelSpec| {
            let env_name = spec.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY");
            let api_key = std::env::var(env_name).map_err(|_| {
                RagoError::provider(
                    ProviderErrorCode::AuthFailed,
                    "missing model backend credentials in environment",
                )
            })?;
            let mut cfg = OpenAiConfig::new(api_key, &spec.model_id);
            if let Some(base_url) = &spec.base_url {
                cfg = cfg.with_base_url(base_url);
            }
            let model = OpenAiResponsesModel::new(cfg)?;
            Ok(Arc::new(model))
        });

        #[cfg(feature = "openai-compat")]
        self.register_factory("openai-compat", |spec: &ModelSpec| {
            let base_url = spec
                .base_url
                .clone()
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
            let mut cfg = OpenAiCompatConfig::new(base_url, &spec.model_id);
            if let Some(env_name) = &spec.api_key_env
                && let Ok(key) = std::env::var(env_name)
            {
                cfg = cfg.with_api_key(key);
            }
            let model = OpenAiCompatModel::new(cfg)?;
            Ok(Arc::new(model))
        });

        #[cfg(feature = "anthropic")]
        self.register_factory("anthropic", |spec: &ModelSpec| {
            let env_name = spec.api_key_env.as_deref().unwrap_or("ANTHROPIC_API_KEY");
            let api_key = std::env::var(env_name).map_err(|_| {
                RagoError::provider(
                    ProviderErrorCode::AuthFailed,
                    "missing model backend credentials in environment",
                )
            })?;
            let mut cfg = AnthropicConfig::new(api_key, &spec.model_id);
            if let Some(base_url) = &spec.base_url {
                cfg = cfg.with_base_url(base_url);
            }
            let model = AnthropicMessagesModel::new(cfg)?;
            Ok(Arc::new(model))
        });

        #[cfg(feature = "gemini")]
        self.register_factory("gemini", |spec: &ModelSpec| {
            let env_name = spec.api_key_env.as_deref().unwrap_or("GEMINI_API_KEY");
            let api_key = std::env::var(env_name).map_err(|_| {
                RagoError::provider(
                    ProviderErrorCode::AuthFailed,
                    "missing model backend credentials in environment",
                )
            })?;
            let mut cfg = GeminiConfig::new(api_key, &spec.model_id);
            if let Some(base_url) = &spec.base_url {
                cfg = cfg.with_base_url(base_url);
            }
            let model = GeminiModel::new(cfg)?;
            Ok(Arc::new(model))
        });
    }

    /// Registers a custom driver factory (e.g., Anthropic, Gemini, or proprietary gateway).
    pub fn register_factory<F>(&mut self, provider_id: impl Into<String>, factory: F)
    where
        F: Fn(&ModelSpec) -> Result<Arc<dyn Model>, RagoError> + Send + Sync + 'static,
    {
        self.factories.insert(provider_id.into(), Arc::new(factory));
    }

    /// Registers a pre-built model instance (useful for `MockModel` or pre-configured clients).
    pub fn register_model(&mut self, provider_id: impl Into<String>, model: Arc<dyn Model>) {
        self.overrides.insert(provider_id.into(), model);
    }

    /// Resolves a `ModelSpec` to a `Model` instance, preferring explicit overrides before factories.
    pub fn resolve_model(&self, spec: &ModelSpec) -> Result<Arc<dyn Model>, RagoError> {
        if let Some(model) = self.overrides.get(&spec.provider) {
            return Ok(Arc::clone(model));
        }
        if let Some(factory) = self.factories.get(&spec.provider) {
            return factory(spec);
        }
        Err(RagoError::provider(
            ProviderErrorCode::UnsupportedProvider,
            "requested model provider driver is not registered",
        ))
    }

    pub fn list_providers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .factories
            .keys()
            .chain(self.overrides.keys())
            .cloned()
            .collect();
        names.sort();
        names.dedup();
        names
    }
}

#[cfg(test)]
mod tests {
    use rago_core::MockModel;

    use super::*;

    #[test]
    fn custom_factory_and_override_precedence_and_unsupported_error() {
        let mut reg = ProviderRegistry::new();
        reg.register_factory("custom-llm", |spec| {
            Ok(Arc::new(MockModel::new("custom-llm", &spec.model_id)))
        });

        let spec = ModelSpec {
            provider: "custom-llm".to_string(),
            model_id: "sovereign-v1".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        };
        let resolved = reg.resolve_model(&spec).unwrap();
        assert_eq!(resolved.provider_id(), "custom-llm");
        assert_eq!(resolved.model_id(), "sovereign-v1");

        // Override wins over factory
        reg.register_model(
            "custom-llm",
            Arc::new(MockModel::new("custom-llm", "override-v2")),
        );
        let resolved2 = reg.resolve_model(&spec).unwrap();
        assert_eq!(resolved2.model_id(), "override-v2");

        // Unknown provider returns scrubbed UnsupportedProvider
        let unknown = ModelSpec {
            provider: "nonexistent".to_string(),
            model_id: "m".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        };
        let err = match reg.resolve_model(&unknown) {
            Ok(_) => panic!("expected UnsupportedProvider error"),
            Err(e) => e,
        };
        assert!(matches!(
            err,
            RagoError::Provider {
                code: ProviderErrorCode::UnsupportedProvider,
                ..
            }
        ));
    }
}
