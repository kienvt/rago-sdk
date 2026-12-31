use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::RagoError;
use crate::types::{AiRiskTier, DataClassification};

/// Optional token pricing in USD per 1,000,000 tokens used to enforce `BudgetSpec.max_cost_usd`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_1m_usd: f64,
    pub output_per_1m_usd: f64,
}

impl ModelPricing {
    pub const fn new(input_per_1m_usd: f64, output_per_1m_usd: f64) -> Self {
        Self {
            input_per_1m_usd,
            output_per_1m_usd,
        }
    }

    pub fn estimate_usd(&self, usage: &crate::types::TokenUsage) -> f64 {
        let input_cost = (usage.prompt_tokens as f64 / 1_000_000.0) * self.input_per_1m_usd;
        let output_cost = (usage.completion_tokens as f64 / 1_000_000.0) * self.output_per_1m_usd;
        (input_cost + output_cost).max(0.0)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional direct API key (skipped during serialization and redacted in `Debug`).
    #[serde(default, skip_serializing)]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Size of the model's context window in tokens. When set, the agent compacts the conversation
    /// to fit it instead of using the fixed default (#151).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Arbitrary provider-specific JSON fields merged into the top-level request payload
    /// (e.g. `chat_template_kwargs: { enable_thinking: false }` for vLLM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_stream_usage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tool_schemas: Option<bool>,
    #[serde(default)]
    pub exact_endpoint_url: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl std::fmt::Debug for ModelSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelSpec")
            .field("provider", &self.provider)
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("temperature", &self.temperature)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("context_window_tokens", &self.context_window_tokens)
            .field("top_p", &self.top_p)
            .field("frequency_penalty", &self.frequency_penalty)
            .field("presence_penalty", &self.presence_penalty)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("extra_body", &self.extra_body)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("stream_idle_timeout_secs", &self.stream_idle_timeout_secs)
            .field("include_stream_usage", &self.include_stream_usage)
            .field("strict_tool_schemas", &self.strict_tool_schemas)
            .field("exact_endpoint_url", &self.exact_endpoint_url)
            .field("pricing", &self.pricing)
            .finish()
    }
}

impl Default for ModelSpec {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model_id: String::new(),
            base_url: None,
            api_key_env: None,
            api_key: None,
            temperature: None,
            max_output_tokens: None,
            context_window_tokens: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            reasoning_effort: None,
            extra_body: None,
            connect_timeout_secs: None,
            request_timeout_secs: None,
            stream_idle_timeout_secs: None,
            include_stream_usage: None,
            strict_tool_schemas: None,
            exact_endpoint_url: false,
            pricing: None,
        }
    }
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
    /// How many tool calls one run may execute in total (`None` = no limit, `0` = none). Calls over
    /// the limit are refused and the model is asked to answer with what it already has (#149).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<u32>,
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
            max_tool_calls: None,
        }
    }
}

/// How much of a stored conversation is sent back to the model (#137). Whichever limit is reached
/// first applies; an unset field keeps the agent's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HistorySpec {
    /// Number of messages. `0` turns automatic recall off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<usize>,
    /// Number of questions, each counted together with its tool calls and answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
}

/// What is left out of the event stream. Use it for channels that end users can read (#136).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EventVisibilitySpec {
    #[serde(default)]
    pub hide_reasoning: bool,
    /// Sends `{}` as the arguments of tools that run on the server. Frontend tools keep theirs,
    /// since the client has to execute them.
    #[serde(default)]
    pub hide_tool_args: bool,
    #[serde(default)]
    pub hide_tool_output: bool,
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
    #[serde(default = "default_true")]
    pub enable_injection_guard: bool,
    #[serde(default = "default_true")]
    pub enable_ngram_guard: bool,
    /// Optional secret prompt segment fingerprinted by `NgramLeakGuard` instead of the full
    /// `AgentSpec.instructions` (prevents false positives when quoting RAG or public examples).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_instructions: Option<String>,
    #[serde(default = "default_ngram_window_size")]
    pub ngram_window_size: usize,
    #[serde(default = "default_ngram_min_matches")]
    pub ngram_min_matches: usize,
    /// Optional SSE holdback buffer in bytes (`Some(0)` disables buffering for minimal TTFT).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdback_bytes: Option<usize>,
    /// Flush safe holdback buffer immediately on sentence boundaries (`. `, `! `, `? `, `\n`).
    #[serde(default)]
    pub flush_on_sentence_boundary: bool,
    /// Additional regex patterns for agent-specific prompt injection detection.
    #[serde(default)]
    pub custom_injection_patterns: Vec<String>,
    /// Tool names authorized to receive unmasked PII arguments right before execution.
    #[serde(default)]
    pub pii_unmask_tools: Vec<String>,
}

fn default_tools() -> Vec<String> {
    vec!["*".to_string()]
}

fn default_true() -> bool {
    true
}

fn default_ngram_window_size() -> usize {
    6
}

fn default_ngram_min_matches() -> usize {
    2
}

impl Default for GuardianSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            block_model_identity: true,
            mask_pii: true,
            canary: true,
            enable_injection_guard: true,
            enable_ngram_guard: true,
            protected_instructions: None,
            ngram_window_size: default_ngram_window_size(),
            ngram_min_matches: default_ngram_min_matches(),
            holdback_bytes: None,
            flush_on_sentence_boundary: false,
            custom_injection_patterns: Vec::new(),
            pii_unmask_tools: Vec::new(),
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
    /// Names of the tools this agent may use. `["*"]` grants every registered tool and is also what
    /// a YAML/JSON spec without a `tools` key gets; `[]` grants none (#159). When `mcp_servers` is
    /// set, `"*"` is ignored: list the local tools by name.
    #[serde(default = "default_tools")]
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
    #[serde(default)]
    pub history: HistorySpec,
    #[serde(default)]
    pub events: EventVisibilitySpec,
}

/// Defaults of a YAML/JSON spec. `id`, `instructions` and `model.model_id` still have to be filled
/// in, otherwise [`AgentSpec::validate`] fails.
impl Default for AgentSpec {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            brand_name: default_brand_name(),
            instructions: String::new(),
            model: ModelSpec::default(),
            tools: default_tools(),
            mcp_servers: Vec::new(),
            skills: Vec::new(),
            policy_profile: None,
            budget: BudgetSpec::default(),
            guardian: GuardianSpec::default(),
            ai_risk_tier: AiRiskTier::default(),
            data_classification: DataClassification::default(),
            strict_grounded: false,
            history: HistorySpec::default(),
            events: EventVisibilitySpec::default(),
        }
    }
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
        if self.model.context_window_tokens == Some(0) {
            return Err(RagoError::InvalidSpec(
                "model.context_window_tokens must be >= 1".to_string(),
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
