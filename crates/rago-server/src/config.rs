use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use rago_agent::ToolRegistry;
use rago_core::{DataClassification, RagoError};
use rago_harness::{CalculatorTool, HttpApiTool, HttpApiToolSpec, SearxngSearch, WebSearchTool};
use serde::{Deserialize, Serialize};

/// Top-level dual-toggle runtime configuration (`platform.toml`) for `rago-server`
/// and Enterprise / Gov-VN modules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub telemetry: OtlpConfig,
    #[serde(default)]
    pub modules: EnterpriseModulesToggle,
    #[serde(default)]
    pub gov_vn: GovVnModulesToggle,
    #[serde(default)]
    pub gateways: GatewayBridgeConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
}

/// Tools that agents of the stand-alone server may use, declared without writing Rust (#153, #155).
/// An agent still has to be granted them through `tools` in its spec.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    /// Registers the `calculator` tool.
    #[serde(default)]
    pub calculator: bool,
    /// Address of a SearXNG instance; registers the `web_search` tool.
    #[serde(default)]
    pub searxng_url: Option<String>,
    /// One tool per HTTP API endpoint (`[[tools.http]]`).
    #[serde(default)]
    pub http: Vec<HttpApiToolSpec>,
}

impl ToolsConfig {
    pub fn build_registry(&self) -> Result<ToolRegistry, RagoError> {
        let mut registry = ToolRegistry::new();
        if self.calculator {
            registry.register(CalculatorTool);
        }
        if let Some(url) = &self.searxng_url {
            registry.register(WebSearchTool::new(Arc::new(SearxngSearch::new(url)?)));
        }
        for spec in &self.http {
            if registry.get(&spec.name).is_some() {
                return Err(RagoError::InvalidSpec(format!(
                    "tool '{}' is declared twice",
                    spec.name
                )));
            }
            registry.register(HttpApiTool::new(spec.clone())?);
        }
        Ok(registry)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerApiKeyConfig {
    /// Raw token (prefer `token_env` in production deployments).
    #[serde(default)]
    pub token: Option<String>,
    /// Environment variable name holding the bearer token.
    #[serde(default)]
    pub token_env: Option<String>,
    pub subject_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub department_ids: Vec<String>,
    #[serde(default)]
    pub clearance_level: DataClassification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub agent_specs_dir: Option<String>,
    #[serde(default)]
    pub require_auth: bool,
    /// When `require_auth = false`, whether to trust client-supplied `X-Rago-Tenant-Id` /
    /// `X-Rago-Subject-Id` headers. Defaults to `false` to prevent tenant spoofing.
    #[serde(default)]
    pub allow_unauthenticated_headers: bool,
    /// Optional path to a `PolicyGate` TOML file loaded into `SecurityGuard` at server startup.
    #[serde(default)]
    pub policy_file: Option<String>,
    /// Static API keys configured in `platform.toml` (also supplemented by `RAGO_API_KEYS` env var).
    #[serde(default)]
    pub api_keys: Vec<ServerApiKeyConfig>,
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Deletes conversations that have been inactive for this many days (`None` keeps them, #147).
    #[serde(default)]
    pub session_retention_days: Option<u32>,
}

fn default_bind_addr() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_profile() -> String {
    "standard".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            agent_specs_dir: None,
            require_auth: false,
            allow_unauthenticated_headers: false,
            policy_file: None,
            api_keys: Vec::new(),
            profile: default_profile(),
            session_retention_days: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_otlp_endpoint")]
    pub otlp_endpoint: String,
    #[serde(default)]
    pub json_logs: bool,
}

fn default_service_name() -> String {
    "rago-server".to_string()
}

fn default_otlp_endpoint() -> String {
    "http://127.0.0.1:4318/v1/traces".to_string()
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            service_name: default_service_name(),
            otlp_endpoint: default_otlp_endpoint(),
            json_logs: false,
        }
    }
}

/// Runtime dual-toggle flags for `rago-enterprise`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseModulesToggle {
    #[serde(default)]
    pub enterprise_routing: bool,
    #[serde(default)]
    pub air_gapped_only: bool,
    #[serde(default)]
    pub enterprise_iam: bool,
    #[serde(default)]
    pub document_acl: bool,
    #[serde(default)]
    pub enterprise_audit: bool,
    #[serde(default)]
    pub tamper_evident_audit: bool,
}

/// Runtime dual-toggle flags for `rago-gov-vn`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovVnModulesToggle {
    #[serde(default)]
    pub enforce_ai_risk_tier: bool,
    #[serde(default)]
    pub data_classification_hwm: bool,
    #[serde(default)]
    pub vn_pii_pack: bool,
    #[serde(default)]
    pub strict_grounded_mode: bool,
    #[serde(default)]
    pub admin_docs: bool,
}

fn default_webhook_skew_secs() -> i64 {
    300
}

/// HMAC shared secrets per external polyglot gateway channel (`channel_id -> secret`)
/// with replay protection (`X-Rago-Timestamp` + `X-Rago-Nonce`) enabled by default (S18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayBridgeConfig {
    #[serde(default)]
    pub channel_secrets: BTreeMap<String, String>,
    /// Maximum allowed clock skew in seconds for `X-Rago-Timestamp` (default 300s).
    #[serde(default = "default_webhook_skew_secs")]
    pub max_timestamp_skew_secs: i64,
    /// Optional compatibility switch for legacy body-only signatures without timestamp/nonce
    /// (default `false` — fail-closed against replay attacks per S18).
    #[serde(default)]
    pub allow_legacy_body_only_hmac: bool,
}

impl Default for GatewayBridgeConfig {
    fn default() -> Self {
        Self {
            channel_secrets: BTreeMap::new(),
            max_timestamp_skew_secs: default_webhook_skew_secs(),
            allow_legacy_body_only_hmac: false,
        }
    }
}

impl PlatformConfig {
    pub fn from_toml_str(raw: &str) -> Result<Self, RagoError> {
        toml::from_str(raw)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid platform.toml: {e}")))
    }

    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, RagoError> {
        let content = std::fs::read_to_string(path.as_ref())
            .map_err(|e| RagoError::InvalidSpec(format!("failed reading platform.toml: {e}")))?;
        Self::from_toml_str(&content)
    }
}
