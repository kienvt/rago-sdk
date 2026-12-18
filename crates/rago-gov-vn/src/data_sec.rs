use async_trait::async_trait;
use rago_core::{
    DataClassification, ModelRouterHook, RagoError, RouteDecision, RouteRequest, RunContext,
};
use serde::{Deserialize, Serialize};

/// Computes High-Water Mark `DataClassification` across any combination of inputs/documents.
/// Compliant with Luật An ninh dữ liệu 39/2026/QH16 (5 levels: Level1Public .. Level5TopSecret).
#[derive(Debug, Default, Clone, Copy)]
pub struct HighWaterMarkTracker;

impl HighWaterMarkTracker {
    pub fn compute(levels: &[DataClassification]) -> DataClassification {
        levels
            .iter()
            .copied()
            .max()
            .unwrap_or(DataClassification::Level1Public)
    }

    pub fn elevate(ctx: &mut RunContext, incoming: DataClassification) -> DataClassification {
        ctx.elevate_data_classification(incoming);
        ctx.data_classification
    }
}

/// Returns `true` when encryption-at-rest is mandatory under Luật ANDL 39/2026/QH16 (Level 3+).
pub fn requires_encryption_at_rest(level: DataClassification) -> bool {
    level >= DataClassification::Level3Confidential
}

/// Returns the isolated storage partition tag corresponding to `level`.
pub fn storage_partition_tag(level: DataClassification) -> &'static str {
    match level {
        DataClassification::Level1Public => "vn-public-l1",
        DataClassification::Level2Internal => "vn-internal-l2",
        DataClassification::Level3Confidential => "vn-sovereign-l3",
        DataClassification::Level4Secret => "vn-sovereign-l4",
        DataClassification::Level5TopSecret => "vn-sovereign-l5-airgap",
    }
}

/// Dual-toggle configuration for `SovereignDataRouter` (Luật ANDL 39/2026/QH16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SovereignDataConfig {
    /// Runtime toggle: when `false`, behaves as `NoOpModelRouter`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// On-Prem provider id required for Level 3+ data (e.g. `"openai-compat"`).
    #[serde(default = "default_on_prem_provider")]
    pub on_prem_provider: String,
    /// On-Prem model id required for Level 3+ data.
    #[serde(default = "default_on_prem_model")]
    pub on_prem_model_id: String,
    /// Public cloud provider names that MUST NEVER receive Level 3+ data.
    #[serde(default = "default_public_providers")]
    pub forbidden_public_providers: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_on_prem_provider() -> String {
    "openai-compat".to_string()
}

fn default_on_prem_model() -> String {
    "vn-sovereign-llm".to_string()
}

fn default_public_providers() -> Vec<String> {
    vec![
        "openai".to_string(),
        "anthropic".to_string(),
        "gemini".to_string(),
    ]
}

impl Default for SovereignDataConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            on_prem_provider: default_on_prem_provider(),
            on_prem_model_id: default_on_prem_model(),
            forbidden_public_providers: default_public_providers(),
        }
    }
}

/// `ModelRouterHook` enforcing High-Water Mark sovereign routing:
/// any context with `DataClassification >= Level3Confidential` is unconditionally forced to
/// On-Prem (`on_prem_only = true`) and fails closed if no sovereign provider is configured.
#[derive(Debug, Clone)]
pub struct SovereignDataRouter {
    config: SovereignDataConfig,
}

impl SovereignDataRouter {
    pub fn new(config: SovereignDataConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl ModelRouterHook for SovereignDataRouter {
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

        let hwm =
            HighWaterMarkTracker::compute(&[req.data_classification, ctx.data_classification]);
        if hwm >= DataClassification::Level3Confidential {
            if self.config.on_prem_provider.trim().is_empty()
                || self
                    .config
                    .forbidden_public_providers
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&self.config.on_prem_provider))
            {
                return Err(RagoError::PolicyDenied(format!(
                    "Luat ANDL 39/2026 fail-closed: DataClassification Level {} cannot route to public cloud",
                    u8::from(hwm)
                )));
            }
            return Ok(RouteDecision {
                provider_id: self.config.on_prem_provider.clone(),
                model_id: self.config.on_prem_model_id.clone(),
                on_prem_only: true,
            });
        }

        Ok(RouteDecision {
            provider_id: req.default_provider.clone(),
            model_id: req.default_model_id.clone(),
            on_prem_only: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn high_water_mark_forces_level3_plus_on_prem_and_fails_closed_if_misconfigured() {
        let hwm = HighWaterMarkTracker::compute(&[
            DataClassification::Level1Public,
            DataClassification::Level2Internal,
            DataClassification::Level4Secret,
        ]);
        assert_eq!(hwm, DataClassification::Level4Secret);
        assert!(requires_encryption_at_rest(hwm));
        assert!(!requires_encryption_at_rest(
            DataClassification::Level2Internal
        ));
        assert_eq!(storage_partition_tag(hwm), "vn-sovereign-l4");

        let router = SovereignDataRouter::new(SovereignDataConfig::default());
        let mut ctx = RunContext::new();
        HighWaterMarkTracker::elevate(&mut ctx, DataClassification::Level3Confidential);

        let decision = router
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o".to_string(),
                    data_classification: DataClassification::Level1Public,
                    tenant_id: "bo-tttt".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(decision.provider_id, "openai-compat");
        assert!(decision.on_prem_only);

        // Misconfigured sovereign router pointing to public "openai" MUST fail closed!
        let bad_router = SovereignDataRouter::new(SovereignDataConfig {
            enabled: true,
            on_prem_provider: "openai".to_string(),
            ..Default::default()
        });
        let err = bad_router
            .select_route(
                &ctx,
                &RouteRequest {
                    default_provider: "openai".to_string(),
                    default_model_id: "gpt-4o".to_string(),
                    data_classification: DataClassification::Level3Confidential,
                    tenant_id: "bo-tttt".to_string(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RagoError::PolicyDenied(_)));
    }
}
