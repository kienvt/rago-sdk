use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::RagoError;
use crate::types::{AiRiskTier, DataClassification};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub model_id: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
}

fn default_provider() -> String {
    "openai".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetSpec {
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    #[serde(default = "default_max_cost_usd")]
    pub max_cost_usd: f64,
    #[serde(default = "default_max_parallel_tools")]
    pub max_parallel_tools: usize,
}

fn default_max_turns() -> u32 {
    10
}

fn default_max_tokens() -> u64 {
    64_000
}

fn default_max_cost_usd() -> f64 {
    2.0
}

fn default_max_parallel_tools() -> usize {
    8
}

impl Default for BudgetSpec {
    fn default() -> Self {
        Self {
            max_turns: default_max_turns(),
            max_tokens: default_max_tokens(),
            max_cost_usd: default_max_cost_usd(),
            max_parallel_tools: default_max_parallel_tools(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardianSpec {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub block_model_identity: bool,
    #[serde(default = "default_true")]
    pub mask_pii: bool,
    #[serde(default = "default_true")]
    pub canary: bool,
}

fn default_true() -> bool {
    true
}

impl Default for GuardianSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            block_model_identity: true,
            mask_pii: true,
            canary: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub id: String,
    pub name: String,
    #[serde(default = "default_brand_name")]
    pub brand_name: String,
    pub instructions: String,
    pub model: ModelSpec,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub policy_profile: Option<String>,
    #[serde(default)]
    pub budget: BudgetSpec,
    #[serde(default)]
    pub guardian: GuardianSpec,
    #[serde(default)]
    pub ai_risk_tier: AiRiskTier,
    #[serde(default)]
    pub data_classification: DataClassification,
    #[serde(default)]
    pub strict_grounded: bool,
}

fn default_brand_name() -> String {
    "Rago AI".to_string()
}

impl AgentSpec {
    pub fn from_yaml_str(yaml: &str) -> Result<Self, RagoError> {
        let spec: Self = serde_yaml_ng::from_str(yaml)?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn from_json_str(json: &str) -> Result<Self, RagoError> {
        let spec: Self = serde_json::from_str(json)?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn from_yaml_file(path: impl AsRef<Path>) -> Result<Self, RagoError> {
        let content = std::fs::read_to_string(path.as_ref())
            .map_err(|e| RagoError::InvalidSpec(format!("failed to read agent spec file: {e}")))?;
        Self::from_yaml_str(&content)
    }

    pub fn validate(&self) -> Result<(), RagoError> {
        if self.id.trim().is_empty() {
            return Err(RagoError::InvalidSpec(
                "agent id must not be empty".to_string(),
            ));
        }
        if self.model.provider.trim().is_empty() {
            return Err(RagoError::InvalidSpec(
                "model.provider must not be empty".to_string(),
            ));
        }
        if self.model.model_id.trim().is_empty() {
            return Err(RagoError::InvalidSpec(
                "model.model_id must not be empty".to_string(),
            ));
        }
        if self.budget.max_turns == 0 {
            return Err(RagoError::InvalidSpec(
                "budget.max_turns must be >= 1".to_string(),
            ));
        }
        if self.budget.max_parallel_tools == 0 {
            return Err(RagoError::InvalidSpec(
                "budget.max_parallel_tools must be >= 1".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamModeSpec {
    Coordinate,
    Route,
    Broadcast,
    Tasks,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSpec {
    pub id: String,
    pub name: String,
    pub mode: TeamModeSpec,
    #[serde(default)]
    pub leader_id: Option<String>,
    pub member_ids: Vec<String>,
    #[serde(default)]
    pub budget: BudgetSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowSpec {
    pub id: String,
    pub name: String,
    pub definition: serde_json::Value,
}
