use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    DataClassification, ModelRouterHook, RagoError, RouteDecision, RouteRequest, RunContext,
};
use serde::{Deserialize, Serialize};
use url::Url;

/// Per-tenant model routing override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantRouteOverride {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub on_prem_only: bool,
}

/// Dual-toggle configuration for `HybridModelRouter` (loaded from `platform.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridRouterConfig {
    /// Runtime toggle: when `false`, `HybridModelRouter` acts as a zero-overhead `NoOp`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Hard Air-Gapped lock: rejects ANY route whose resolved endpoint host is outside
    /// `allowed_internal_hosts` (fail-closed; NEVER falls back to public cloud OpenAI).
    #[serde(default)]
    pub air_gapped_only: bool,
    /// Allowlisted internal hostnames or IPs (e.g. `["127.0.0.1", "localhost", "vllm.internal.corp"]`).
    #[serde(default)]
    pub allowed_internal_hosts: Vec<String>,
    /// Mapping of provider_id -> base_url used for Air-Gapped host validation.
    #[serde(default)]
    pub provider_endpoints: BTreeMap<String, String>,
    /// On-Prem provider id (typically `"openai-compat"`).
    #[serde(default = "default_on_prem_provider")]
    pub on_prem_provider: String,
    /// On-Prem model id (e.g. `"Qwen/Qwen2.5-72B-Instruct"`).
    #[serde(default = "default_on_prem_model")]
    pub on_prem_model_id: String,
    /// Minimum `DataClassification` that forces On-Prem routing (defaults to `Level3Confidential`).
    #[serde(default = "default_on_prem_min_level")]
    pub on_prem_min_classification: DataClassification,
    /// Optional per-tenant overrides.
    #[serde(default)]
    pub tenant_routes: BTreeMap<String, TenantRouteOverride>,
}

fn default_true() -> bool {
    true
}

fn default_on_prem_provider() -> String {
    "openai-compat".to_string()
}

fn default_on_prem_model() -> String {
    "on-prem-default".to_string()
}

fn default_on_prem_min_level() -> DataClassification {
    DataClassification::Level3Confidential
}

impl Default for HybridRouterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            air_gapped_only: false,
            allowed_internal_hosts: vec!["127.0.0.1".to_string(), "localhost".to_string()],
            provider_endpoints: BTreeMap::new(),
            on_prem_provider: default_on_prem_provider(),
            on_prem_model_id: default_on_prem_model(),
            on_prem_min_classification: default_on_prem_min_level(),
            tenant_routes: BTreeMap::new(),
        }
    }
}

/// Validates that a URL targets strictly an allowlisted internal host (fail-closed).
/// Supports exact hostname match or suffix wildcard `*.internal.gov.vn`.
pub fn validate_air_gapped_url(raw_url: &str, allowed_hosts: &[String]) -> Result<(), RagoError> {
    let parsed = Url::parse(raw_url).map_err(|_| {
        RagoError::PolicyDenied("air-gapped validation rejected malformed endpoint URL".to_string())
    })?;
    let host = parsed.host_str().ok_or_else(|| {
        RagoError::PolicyDenied("air-gapped validation rejected URL without host".to_string())
    })?;
    let host_lower = host.to_ascii_lowercase();

    let permitted = allowed_hosts.iter().any(|allowed| {
        let a = allowed.trim().to_ascii_lowercase();
        if let Some(suffix) = a.strip_prefix("*.") {
            host_lower == suffix || host_lower.ends_with(&format!(".{suffix}"))
        } else {
            host_lower == a
        }
    });

    if !permitted {
        return Err(RagoError::PolicyDenied(format!(
            "air-gapped mode blocked outbound endpoint host '{host}'"
        )));
    }
    Ok(())
}

/// Hybrid Cloud / On-Prem / Air-Gapped `ModelRouterHook`.
#[derive(Debug, Clone)]
pub struct HybridModelRouter {
    config: HybridRouterConfig,
}

impl HybridModelRouter {
    pub fn new(config: HybridRouterConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &HybridRouterConfig {
        &self.config
    }

    fn enforce_internal_host(&self, provider_id: &str) -> Result<(), RagoError> {
        let endpoint = self
            .config
            .provider_endpoints
            .get(provider_id)
            .map(String::as_str)
            .or_else(|| {
                if provider_id == "openai" {
                    Some("https://api.openai.com/v1")
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                RagoError::PolicyDenied(format!(
                    "air-gapped / on-prem policy requires an allowlisted internal endpoint for provider '{provider_id}'"
                ))
            })?;

        validate_air_gapped_url(endpoint, &self.config.allowed_internal_hosts)
    }
}

#[async_trait]
impl ModelRouterHook for HybridModelRouter {
    async fn select_route(
        &self,
        ctx: &RunContext,
        req: &RouteRequest,
    ) -> Result<RouteDecision, RagoError> {
        if !self.config.enabled {
            return Ok(RouteDecision {
                provider_id: req.default_provider.clone(),
                model_id: req.default_model_id.clone(),
                on_prem_only: false,
            });
        }

        // Compute effective High-Water Mark classification from both request and context.
        let effective_level = req.data_classification.max(ctx.data_classification);

        let mut decision = if let Some(override_cfg) = self.config.tenant_routes.get(&req.tenant_id)
        {
            RouteDecision {
                provider_id: override_cfg.provider_id.clone(),
                model_id: override_cfg.model_id.clone(),
                on_prem_only: override_cfg.on_prem_only,
            }
        } else {
            RouteDecision {
                provider_id: req.default_provider.clone(),
                model_id: req.default_model_id.clone(),
                on_prem_only: false,
            }
        };

        // Escalate to On-Prem when data classification meets/exceeds threshold or Air-Gapped is locked.
        if effective_level >= self.config.on_prem_min_classification || self.config.air_gapped_only
        {
            decision.on_prem_only = true;
            if decision.provider_id == "openai" || self.config.air_gapped_only {
                // In air-gapped mode, switch default cloud provider to configured on-prem provider,
                // unless a custom non-cloud provider was explicitly selected and allowlisted.
                if decision.provider_id == "openai" {
                    decision.provider_id = self.config.on_prem_provider.clone();
                    decision.model_id = self.config.on_prem_model_id.clone();
                }
            }
        }

        if self.config.air_gapped_only || decision.on_prem_only {
            self.enforce_internal_host(&decision.provider_id)?;
        }

        Ok(decision)
    }
}

/// Composes multiple `ModelRouterHook`s sequentially, preserving the strictest `on_prem_only` decision.
#[derive(Clone, Default)]
pub struct ChainedModelRouter {
    routers: Vec<Arc<dyn ModelRouterHook>>,
}

impl ChainedModelRouter {
    pub fn new(routers: Vec<Arc<dyn ModelRouterHook>>) -> Self {
        Self { routers }
    }
}

#[async_trait]
impl ModelRouterHook for ChainedModelRouter {
    async fn select_route(
        &self,
        ctx: &RunContext,
        req: &RouteRequest,
    ) -> Result<RouteDecision, RagoError> {
        let mut current_req = req.clone();
        let mut strict_on_prem = false;
        let mut last = RouteDecision {
            provider_id: req.default_provider.clone(),
            model_id: req.default_model_id.clone(),
            on_prem_only: false,
        };

        for router in &self.routers {
            let decision = router.select_route(ctx, &current_req).await?;
            strict_on_prem |= decision.on_prem_only;
            current_req.default_provider = decision.provider_id.clone();
            current_req.default_model_id = decision.model_id.clone();
            last = decision;
        }
        last.on_prem_only = strict_on_prem;
        Ok(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hybrid_router_routes_level3_to_on_prem_and_blocks_public_endpoints_in_air_gap() {
        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            "openai-compat".to_string(),
            "https://vllm.internal.gov.vn/v1".to_string(),
        );
        endpoints.insert(
            "openai".to_string(),
            "https://api.openai.com/v1".to_string(),
        );

        let router = HybridModelRouter::new(HybridRouterConfig {
            enabled: true,
            air_gapped_only: false,
            allowed_internal_hosts: vec!["*.internal.gov.vn".to_string(), "127.0.0.1".to_string()],
            provider_endpoints: endpoints.clone(),
            on_prem_provider: "openai-compat".to_string(),
            on_prem_model_id: "qwen2.5-72b".to_string(),
            on_prem_min_classification: DataClassification::Level3Confidential,
            tenant_routes: BTreeMap::new(),
        });

        let ctx = RunContext::new();
        // Level 1 stays on cloud OpenAI.
        let r1 = router
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o-mini".to_string(),
                    data_classification: DataClassification::Level1Public,
                    tenant_id: "t1".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(r1.provider_id, "openai");
        assert!(!r1.on_prem_only);

        // Level 3 forces On-Prem allowlisted endpoint.
        let r3 = router
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o-mini".to_string(),
                    data_classification: DataClassification::Level3Confidential,
                    tenant_id: "t1".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(r3.provider_id, "openai-compat");
        assert_eq!(r3.model_id, "qwen2.5-72b");
        assert!(r3.on_prem_only);

        // Air-gapped router with a non-allowlisted on-prem URL MUST fail closed!
        let bad_airgap = HybridModelRouter::new(HybridRouterConfig {
            enabled: true,
            air_gapped_only: true,
            allowed_internal_hosts: vec!["127.0.0.1".to_string()],
            provider_endpoints: BTreeMap::from([(
                "openai-compat".to_string(),
                "https://evil-cloud.example.com/v1".to_string(),
            )]),
            on_prem_provider: "openai-compat".to_string(),
            on_prem_model_id: "qwen".to_string(),
            ..Default::default()
        });
        let err = bad_airgap
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o".to_string(),
                    data_classification: DataClassification::Level1Public,
                    tenant_id: "t1".to_string(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RagoError::PolicyDenied(_)));
    }

    #[tokio::test]
    async fn runtime_toggle_disabled_falls_back_to_noop() {
        let router = HybridModelRouter::new(HybridRouterConfig {
            enabled: false,
            air_gapped_only: true,
            ..Default::default()
        });
        let decision = router
            .select_route(
                &RunContext::new(),
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o-mini".to_string(),
                    data_classification: DataClassification::Level5TopSecret,
                    tenant_id: "t1".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(decision.provider_id, "openai");
        assert!(!decision.on_prem_only);
    }
}
