use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rago_core::{Model, ModelSpec, ProviderErrorCode, RagoError, RunContext};
use reqwest::Client;
use zeroize::Zeroizing;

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

/// Pluggable API key resolver enabling direct keys, vault lookups, or per-tenant credentials
/// within a single multi-tenant process (without relying on process-global env vars).
pub trait ApiKeyResolver: Send + Sync {
    fn resolve_key(
        &self,
        ctx: Option<&RunContext>,
        spec: &ModelSpec,
    ) -> Result<Option<Zeroizing<String>>, RagoError>;
}

/// Multi-driver registry resolving `ModelSpec` into concrete `Arc<dyn Model>` instances.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    factories: HashMap<String, ModelFactory>,
    overrides: HashMap<String, Arc<dyn Model>>,
    key_resolver: Option<Arc<dyn ApiKeyResolver>>,
    shared_http_client: Option<Client>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        let mut registry = Self::default();
        registry.register_builtin_drivers();
        registry
    }

    /// Attaches a per-tenant / dynamic `ApiKeyResolver` to this registry.
    pub fn with_api_key_resolver(mut self, resolver: Arc<dyn ApiKeyResolver>) -> Self {
        self.key_resolver = Some(resolver);
        self
    }

    /// Attaches a shared `reqwest::Client` connection pool used by all built-in drivers.
    pub fn with_http_client(mut self, client: Client) -> Self {
        self.shared_http_client = Some(client);
        self
    }

    /// Returns `true` when this registry has a dynamic per-context `ApiKeyResolver`.
    pub fn has_api_key_resolver(&self) -> bool {
        self.key_resolver.is_some()
    }

    fn resolve_key_for(
        &self,
        ctx: Option<&RunContext>,
        spec: &ModelSpec,
        default_env: Option<&str>,
    ) -> Result<Option<Zeroizing<String>>, RagoError> {
        // 1. Direct key on ModelSpec
        if let Some(ref direct) = spec.api_key
            && !direct.trim().is_empty()
        {
            return Ok(Some(Zeroizing::new(direct.clone())));
        }
        // 2. Custom per-tenant ApiKeyResolver
        if let Some(ref resolver) = self.key_resolver
            && let Some(key) = resolver.resolve_key(ctx, spec)?
            && !key.trim().is_empty()
        {
            return Ok(Some(key));
        }
        // 3. Environment variable fallback
        if let Some(env_name) = spec.api_key_env.as_deref().or(default_env)
            && let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return Ok(Some(Zeroizing::new(val)));
        }
        Ok(None)
    }

    fn build_builtin_model(
        &self,
        ctx: Option<&RunContext>,
        spec: &ModelSpec,
    ) -> Option<Result<Arc<dyn Model>, RagoError>> {
        match spec.provider.as_str() {
            #[cfg(feature = "openai")]
            "openai" => {
                let key = match self.resolve_key_for(ctx, spec, Some("OPENAI_API_KEY")) {
                    Ok(Some(k)) => k,
                    Ok(None) => {
                        return Some(Err(RagoError::provider(
                            ProviderErrorCode::AuthFailed,
                            "missing model backend credentials",
                        )));
                    }
                    Err(e) => return Some(Err(e)),
                };
                let mut cfg = OpenAiConfig::new(key.as_str(), &spec.model_id);
                if let Some(base_url) = &spec.base_url {
                    cfg = cfg.with_base_url(base_url);
                }
                if let Some(t) = spec.connect_timeout_secs {
                    cfg = cfg.with_connect_timeout(Duration::from_secs(t));
                }
                if let Some(t) = spec.request_timeout_secs {
                    cfg.timeout = Duration::from_secs(t);
                }
                if let Some(t) = spec.stream_idle_timeout_secs {
                    cfg = cfg.with_stream_idle_timeout(Duration::from_secs(t));
                }
                if let Some(strict) = spec.strict_tool_schemas {
                    cfg = cfg.with_strict_tool_schemas(strict);
                }
                if let Some(ref client) = self.shared_http_client {
                    cfg = cfg.with_http_client(client.clone());
                }
                Some(OpenAiResponsesModel::new(cfg).map(|m| Arc::new(m) as Arc<dyn Model>))
            }
            #[cfg(feature = "openai-compat")]
            "openai-compat" => {
                let base_url = spec
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
                let mut cfg = OpenAiCompatConfig::new(base_url, &spec.model_id);
                match self.resolve_key_for(ctx, spec, None) {
                    Ok(Some(k)) => {
                        cfg = cfg.with_api_key(k.as_str());
                    }
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
                if let Some(t) = spec.connect_timeout_secs {
                    cfg = cfg.with_connect_timeout(Duration::from_secs(t));
                }
                if let Some(t) = spec.request_timeout_secs {
                    cfg.timeout = Duration::from_secs(t);
                }
                if let Some(t) = spec.stream_idle_timeout_secs {
                    cfg = cfg.with_stream_idle_timeout(Duration::from_secs(t));
                }
                if let Some(inc) = spec.include_stream_usage {
                    cfg = cfg.with_include_stream_usage(inc);
                }
                if let Some(strict) = spec.strict_tool_schemas {
                    cfg = cfg.with_strict_tool_schemas(strict);
                }
                if spec.exact_endpoint_url {
                    cfg = cfg.with_exact_endpoint_url(true);
                }
                if let Some(ref client) = self.shared_http_client {
                    cfg = cfg.with_http_client(client.clone());
                }
                Some(OpenAiCompatModel::new(cfg).map(|m| Arc::new(m) as Arc<dyn Model>))
            }
            #[cfg(feature = "anthropic")]
            "anthropic" => {
                let key = match self.resolve_key_for(ctx, spec, Some("ANTHROPIC_API_KEY")) {
                    Ok(Some(k)) => k,
                    Ok(None) => {
                        return Some(Err(RagoError::provider(
                            ProviderErrorCode::AuthFailed,
                            "missing model backend credentials",
                        )));
                    }
                    Err(e) => return Some(Err(e)),
                };
                let mut cfg = AnthropicConfig::new(key.as_str(), &spec.model_id);
                if let Some(base_url) = &spec.base_url {
                    cfg = cfg.with_base_url(base_url);
                }
                if let Some(t) = spec.connect_timeout_secs {
                    cfg = cfg.with_connect_timeout_secs(t);
                }
                if let Some(t) = spec.request_timeout_secs {
                    cfg.timeout_secs = t;
                }
                if let Some(t) = spec.stream_idle_timeout_secs {
                    cfg = cfg.with_stream_idle_timeout_secs(t);
                }
                if let Some(strict) = spec.strict_tool_schemas {
                    cfg.strict_tool_schemas = strict;
                }
                if let Some(ref client) = self.shared_http_client {
                    cfg = cfg.with_http_client(client.clone());
                }
                Some(AnthropicMessagesModel::new(cfg).map(|m| Arc::new(m) as Arc<dyn Model>))
            }
            #[cfg(feature = "gemini")]
            "gemini" => {
                let key = match self.resolve_key_for(ctx, spec, Some("GEMINI_API_KEY")) {
                    Ok(Some(k)) => k,
                    Ok(None) => {
                        return Some(Err(RagoError::provider(
                            ProviderErrorCode::AuthFailed,
                            "missing model backend credentials",
                        )));
                    }
                    Err(e) => return Some(Err(e)),
                };
                let mut cfg = GeminiConfig::new(key.as_str(), &spec.model_id);
                if let Some(base_url) = &spec.base_url {
                    cfg = cfg.with_base_url(base_url);
                }
                if let Some(t) = spec.connect_timeout_secs {
                    cfg = cfg.with_connect_timeout_secs(t);
                }
                if let Some(t) = spec.request_timeout_secs {
                    cfg.timeout_secs = t;
                }
                if let Some(t) = spec.stream_idle_timeout_secs {
                    cfg = cfg.with_stream_idle_timeout_secs(t);
                }
                if let Some(ref client) = self.shared_http_client {
                    cfg = cfg.with_http_client(client.clone());
                }
                Some(GeminiModel::new(cfg).map(|m| Arc::new(m) as Arc<dyn Model>))
            }
            _ => None,
        }
    }

    fn register_builtin_drivers(&mut self) {
        // Built-in providers are listed via `builtin_provider_names()` and resolved dynamically
        // with `key_resolver` and `shared_http_client`. Custom factories can still override them.
    }

    fn builtin_provider_names() -> Vec<&'static str> {
        let names: &[&str] = &[
            #[cfg(feature = "openai")]
            "openai",
            #[cfg(feature = "openai-compat")]
            "openai-compat",
            #[cfg(feature = "anthropic")]
            "anthropic",
            #[cfg(feature = "gemini")]
            "gemini",
        ];
        names.to_vec()
    }

    /// Registers a custom driver factory (e.g., proprietary gateway or custom driver).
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

    /// Resolves a `ModelSpec` to a `Model` instance, preferring explicit overrides,
    /// then custom factories, then built-in drivers.
    pub fn resolve_model(&self, spec: &ModelSpec) -> Result<Arc<dyn Model>, RagoError> {
        self.resolve_model_with_context(None, spec)
    }

    /// Resolves a `ModelSpec` using tenant/subject context (enabling per-tenant API keys).
    pub fn resolve_model_for_context(
        &self,
        ctx: &RunContext,
        spec: &ModelSpec,
    ) -> Result<Arc<dyn Model>, RagoError> {
        self.resolve_model_with_context(Some(ctx), spec)
    }

    fn resolve_model_with_context(
        &self,
        ctx: Option<&RunContext>,
        spec: &ModelSpec,
    ) -> Result<Arc<dyn Model>, RagoError> {
        if let Some(model) = self.overrides.get(&spec.provider) {
            return Ok(Arc::clone(model));
        }
        if let Some(factory) = self.factories.get(&spec.provider) {
            return factory(spec);
        }
        if let Some(built) = self.build_builtin_model(ctx, spec) {
            return built;
        }
        Err(RagoError::provider(
            ProviderErrorCode::UnsupportedProvider,
            "requested model provider driver is not registered",
        ))
    }

    pub fn list_providers(&self) -> Vec<String> {
        let mut names: Vec<String> = Self::builtin_provider_names()
            .into_iter()
            .map(ToOwned::to_owned)
            .chain(self.factories.keys().cloned())
            .chain(self.overrides.keys().cloned())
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
            ..Default::default()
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
            ..Default::default()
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
