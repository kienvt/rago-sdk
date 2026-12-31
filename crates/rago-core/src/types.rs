use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Provider-encrypted reasoning block that must be replayed verbatim (#122).
    RedactedThinking {
        data: String,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base64: Option<String>,
        mime_type: String,
    },
    File {
        filename: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    ToolCall(ToolCallRequest),
    ToolResult {
        call_id: String,
        output: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentPart>,
    #[serde(default = "Utc::now")]
    pub timestamp: DateTime<Utc>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentPart::Text { text: text.into() }],
            timestamp: Utc::now(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentPart::Text { text: text.into() }],
            timestamp: Utc::now(),
        }
    }

    pub fn user_with_parts(parts: Vec<ContentPart>) -> Self {
        Self {
            role: Role::User,
            content: parts,
            timestamp: Utc::now(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
            timestamp: Utc::now(),
        }
    }

    pub fn assistant_with_parts(parts: Vec<ContentPart>) -> Self {
        Self {
            role: Role::Assistant,
            content: parts,
            timestamp: Utc::now(),
        }
    }

    pub fn tool_result(
        call_id: impl Into<String>,
        output: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                call_id: call_id.into(),
                output: output.into(),
                is_error,
            }],
            timestamp: Utc::now(),
        }
    }

    /// Removes provider reasoning blocks, which are only needed to continue the same question.
    pub fn without_reasoning(mut self) -> Self {
        self.content.retain(|part| {
            !matches!(
                part,
                ContentPart::Thinking { .. } | ContentPart::RedactedThinking { .. }
            )
        });
        self
    }

    pub fn text_content(&self) -> String {
        let mut buf = String::new();
        for part in &self.content {
            if let ContentPart::Text { text } = part {
                buf.push_str(text);
            }
        }
        buf
    }
}

/// Reserved sentinel JSON key carried in `ToolCallRequest.arguments` when a provider driver
/// receives syntactically malformed JSON tool arguments (#99, #109), enabling `Agent` to feed a
/// corrective `ToolResult { is_error: true }` back to the model instead of crashing or running `{}`.
pub const MALFORMED_TOOL_ARGS_KEY: &str = "__rago_malformed_tool_args_error";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub taint: TaintLevel,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            taint: TaintLevel::Trusted,
            metadata: BTreeMap::new(),
        }
    }

    pub fn untrusted(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            taint: TaintLevel::Untrusted,
            metadata: BTreeMap::new(),
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            taint: TaintLevel::Trusted,
            metadata: BTreeMap::new(),
        }
    }
}

impl From<String> for ToolOutput {
    fn from(value: String) -> Self {
        Self::ok(value)
    }
}

impl From<&str> for ToolOutput {
    fn from(value: &str) -> Self {
        Self::ok(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCapability {
    ReadFs,
    WriteFs,
    ExecShell,
    Network,
    ExternalWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaintLevel {
    #[default]
    Trusted = 0,
    External = 1,
    Untrusted = 2,
}

/// 5-level data security classification aligned with Vietnam Data Security Law 39/2026/QH16.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum DataClassification {
    #[default]
    Level1Public = 1,
    Level2Internal = 2,
    Level3Confidential = 3,
    Level4Secret = 4,
    Level5TopSecret = 5,
}

impl From<DataClassification> for u8 {
    fn from(value: DataClassification) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for DataClassification {
    type Error = String;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Level1Public),
            2 => Ok(Self::Level2Internal),
            3 => Ok(Self::Level3Confidential),
            4 => Ok(Self::Level4Secret),
            5 => Ok(Self::Level5TopSecret),
            other => Err(format!("data classification must be in 1..=5, got {other}")),
        }
    }
}

/// 3-tier AI risk classification aligned with Vietnam AI Law 134/2025/QH15.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiRiskTier {
    #[default]
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_schema: serde_json::Value,
    #[serde(default)]
    pub capabilities: Vec<ToolCapability>,
    #[serde(default)]
    pub default_taint: TaintLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

impl TokenUsage {
    pub fn add_assign(&mut self, other: TokenUsage) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructuredOutputSpec {
    pub name: String,
    pub schema: serde_json::Value,
    #[serde(default = "default_true")]
    pub strict: bool,
}

fn default_true() -> bool {
    true
}

/// Flexible structured/JSON response format specification for LLM backends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ResponseFormat {
    JsonSchema(StructuredOutputSpec),
    JsonObject,
    Raw(serde_json::Value),
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model_id: String,
    pub instructions: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    pub structured_output: Option<StructuredOutputSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    /// Optional deterministic routing key for provider-side prompt caching (e.g., OpenAI `prompt_cache_key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    /// Controls whether and which tool the model must call (`None` = provider default, #150).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// Allows or forbids several tool calls in one turn (`None` = provider default, #150).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
}

/// Provider-neutral tool selection directive (#150).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides whether to call a tool.
    Auto,
    /// The model must answer without calling any tool.
    None,
    /// The model must call at least one tool.
    Required,
    /// The model must call this tool.
    Tool { name: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRequest>,
    #[serde(default)]
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ModelStreamChunk {
    ThinkingDelta(String),
    /// Cryptographic reasoning signature emitted by Anthropic (`signature_delta`, #107) or
    /// Google Gemini 2.5/3 (`thoughtSignature`, #106) for multi-turn tool-call round-tripping.
    ThinkingSignature(String),
    /// A finished `ContentPart::Thinking` / `ContentPart::RedactedThinking` block exactly as the
    /// provider produced it (#120, #121, #122). It is kept for replay only and must never be shown
    /// to users: displayable reasoning is streamed separately as `ThinkingDelta`.
    ThinkingBlock(ContentPart),
    TextDelta(String),
    ToolCall(ToolCallRequest),
    Usage(TokenUsage),
    FinishReason(String),
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Principal {
    pub subject_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub department_ids: Vec<String>,
    #[serde(default)]
    pub clearance_level: DataClassification,
}

#[derive(Debug, Clone)]
pub struct RunContext {
    pub run_id: String,
    pub session_id: String,
    pub tenant_id: String,
    pub principal: Option<Principal>,
    pub taint: TaintLevel,
    pub data_classification: DataClassification,
    pub allowed_capabilities: Option<BTreeSet<ToolCapability>>,
    pub metadata: BTreeMap<String, serde_json::Value>,
    pub cancel: CancellationToken,
}

impl Default for RunContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RunContext {
    pub fn new() -> Self {
        Self {
            run_id: Uuid::new_v4().to_string(),
            session_id: Uuid::new_v4().to_string(),
            tenant_id: "default".to_string(),
            principal: None,
            taint: TaintLevel::Trusted,
            data_classification: DataClassification::Level1Public,
            allowed_capabilities: None,
            metadata: BTreeMap::new(),
            cancel: CancellationToken::new(),
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn elevate_taint(&mut self, level: TaintLevel) {
        if level > self.taint {
            self.taint = level;
        }
    }

    pub fn elevate_data_classification(&mut self, level: DataClassification) {
        if level > self.data_classification {
            self.data_classification = level;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunInput {
    pub message: String,
    #[serde(default)]
    pub history: Vec<Message>,
    #[serde(default)]
    pub attachments: Vec<ContentPart>,
    #[serde(default)]
    pub structured_output: Option<StructuredOutputSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
    /// Ephemeral frontend/external tools registered only for this run.
    /// When the model invokes one of these tools, the runtime pauses and returns the
    /// pending tool call(s) so the client can execute them and resume on the next turn.
    #[serde(default)]
    pub frontend_tools: Vec<ToolDefinition>,
    /// Internal trust flag: when `false` (default for all untrusted client/HTTP/AG-UI inputs),
    /// any `Role::System` message inside `history` is rejected by the runtime.
    #[serde(skip)]
    pub trust_system_history: bool,
    /// Marks `history` as a transcript sent by an untrusted client (AG-UI, HTTP) rather than built
    /// by host code (#129, #130, #144). The runtime then prefers the history it stored itself, and
    /// only accepts tool results that answer a frontend tool call it is waiting for.
    #[serde(skip)]
    pub client_history: bool,
}

/// Removes everything a client could forge in a transcript it sent back: reasoning blocks, tool
/// calls whose name fails `keep_tool`, and tool results that do not answer a kept call (#130).
pub fn strip_unverified_client_parts(
    history: Vec<Message>,
    keep_tool: impl Fn(&str) -> bool,
) -> Vec<Message> {
    let mut kept_calls: BTreeSet<String> = BTreeSet::new();
    history
        .into_iter()
        .filter_map(|mut msg| {
            let role = msg.role;
            msg.content.retain(|part| match part {
                ContentPart::Thinking { .. } | ContentPart::RedactedThinking { .. } => false,
                ContentPart::ToolCall(call) => {
                    let keep = role == Role::Assistant && keep_tool(&call.name);
                    if keep {
                        kept_calls.insert(call.call_id.clone());
                    }
                    keep
                }
                ContentPart::ToolResult { call_id, .. } => {
                    role == Role::Tool && kept_calls.remove(call_id)
                }
                _ => true,
            });
            (!msg.content.is_empty()).then_some(msg)
        })
        .collect()
}

impl RunInput {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            history: Vec::new(),
            attachments: Vec::new(),
            structured_output: None,
            response_format: None,
            frontend_tools: Vec::new(),
            trust_system_history: false,
            client_history: false,
        }
    }

    /// Creates a `RunInput` continuing directly from an existing ordered message list
    /// (e.g. ending in `Role::Tool` or `Role::System`) without appending an empty `User` message.
    pub fn from_messages(messages: Vec<Message>) -> Self {
        Self {
            message: String::new(),
            history: messages,
            attachments: Vec::new(),
            structured_output: None,
            response_format: None,
            frontend_tools: Vec::new(),
            trust_system_history: false,
            client_history: false,
        }
    }

    pub fn with_history(mut self, history: Vec<Message>) -> Self {
        self.history = history;
        self
    }

    pub fn with_frontend_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.frontend_tools = tools;
        self
    }

    pub fn with_response_format(mut self, format: ResponseFormat) -> Self {
        self.response_format = Some(format);
        self
    }

    /// Marks `history` as coming from trusted host code so `Role::System` continuation messages
    /// are permitted. Never enable for untrusted client/HTTP payloads.
    pub fn with_trusted_system_history(mut self, trust: bool) -> Self {
        self.trust_system_history = trust;
        self
    }

    /// Marks `history` as supplied by an untrusted client. See [`RunInput::client_history`].
    pub fn with_client_history(mut self, client_history: bool) -> Self {
        self.client_history = client_history;
        self
    }

    pub fn with_attachment(mut self, part: ContentPart) -> Self {
        self.attachments.push(part);
        self
    }

    pub fn with_image_url(mut self, url: impl Into<String>, mime_type: impl Into<String>) -> Self {
        self.attachments.push(ContentPart::Image {
            url: Some(url.into()),
            base64: None,
            mime_type: mime_type.into(),
        });
        self
    }

    pub fn with_image_base64(
        mut self,
        base64: impl Into<String>,
        mime_type: impl Into<String>,
    ) -> Self {
        self.attachments.push(ContentPart::Image {
            url: None,
            base64: Some(base64.into()),
            mime_type: mime_type.into(),
        });
        self
    }

    pub fn with_structured_output(mut self, spec: StructuredOutputSpec) -> Self {
        self.structured_output = Some(spec);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunOutput {
    pub run_id: String,
    pub text: String,
    pub usage: TokenUsage,
    pub turns: u32,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl RunOutput {
    /// Returns the provider-reported `finish_reason` (e.g. `"stop"`, `"length"`, `"tool_calls"`).
    pub fn finish_reason(&self) -> Option<&str> {
        self.metadata
            .get("rago.finish_reason")
            .and_then(serde_json::Value::as_str)
    }

    /// Returns frontend/external tool calls awaiting client execution, if the run paused for them.
    pub fn pending_frontend_tool_calls(&self) -> Vec<ToolCallRequest> {
        self.metadata
            .get("rago.pending_frontend_tool_calls")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
}

/// Durable summary record of an executed agent run persisted to the `runs` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub session_id: String,
    pub tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub agent_id: String,
    #[serde(default)]
    pub model_id: String,
    pub status: String,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub tools_used: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Filters for `Storage::query_runs` (#148). An unset field matches everything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunQuery {
    pub session_id: Option<String>,
    pub subject_id: Option<String>,
    /// With `subject_id` set, also returns runs that have no subject.
    pub include_unowned: bool,
    pub agent_id: Option<String>,
    pub status: Option<String>,
    /// Inclusive.
    pub created_from: Option<DateTime<Utc>>,
    /// Exclusive, so consecutive ranges never count a run twice.
    pub created_to: Option<DateTime<Utc>>,
    pub limit: usize,
    pub offset: usize,
}

impl Default for RunQuery {
    fn default() -> Self {
        Self {
            session_id: None,
            subject_id: None,
            include_unowned: false,
            agent_id: None,
            status: None,
            created_from: None,
            created_to: None,
            limit: 100,
            offset: 0,
        }
    }
}

impl RunQuery {
    pub fn matches(&self, run: &RunRecord) -> bool {
        let same = |wanted: &Option<String>, actual: &str| {
            wanted.as_deref().is_none_or(|wanted| wanted == actual)
        };
        same(&self.session_id, &run.session_id)
            && same(&self.agent_id, &run.agent_id)
            && same(&self.status, &run.status)
            && self
                .subject_id
                .as_ref()
                .is_none_or(|wanted| match &run.subject_id {
                    Some(actual) => actual == wanted,
                    None => self.include_unowned,
                })
            && self.created_from.is_none_or(|from| run.created_at >= from)
            && self.created_to.is_none_or(|to| run.created_at < to)
    }
}

/// One stored conversation, as returned by `Storage::list_sessions` (#147).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub message_count: u64,
    pub created_at: DateTime<Utc>,
    pub last_activity_at: DateTime<Utc>,
}

/// External or internal RAG context snippet returned by `KnowledgeRetriever` before model invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievedContext {
    pub content: String,
    pub source_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(default)]
    pub data_classification: DataClassification,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOwner {
    pub tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunCheckpoint {
    pub checkpoint_id: String,
    pub run_id: String,
    pub session_id: String,
    pub tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
    pub agent_id: String,
    pub state_json: serde_json::Value,
    pub taint: TaintLevel,
    pub data_classification: DataClassification,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub tenant_id: String,
    pub run_id: String,
    pub actor: String,
    pub action: String,
    pub outcome: String,
    #[serde(default)]
    pub details: BTreeMap<String, serde_json::Value>,
}

impl AuditRecord {
    pub fn new(
        tenant_id: impl Into<String>,
        run_id: impl Into<String>,
        actor: impl Into<String>,
        action: impl Into<String>,
        outcome: impl Into<String>,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            tenant_id: tenant_id.into(),
            run_id: run_id.into(),
            actor: actor.into(),
            action: action.into(),
            outcome: outcome.into(),
            details: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ErasureReport {
    pub tenant_id: String,
    pub subject_id: String,
    pub messages_deleted: u64,
    pub checkpoints_deleted: u64,
    pub memories_deleted: u64,
    pub vectors_deleted: u64,
}

/// Persistent long-term memory record scoped to `(tenant_id, subject_id, agent_id)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub memory_id: String,
    pub tenant_id: String,
    pub subject_id: String,
    pub agent_id: String,
    pub key: String,
    pub value: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

impl MemoryRecord {
    pub fn new(
        tenant_id: impl Into<String>,
        subject_id: impl Into<String>,
        agent_id: impl Into<String>,
        key: impl Into<String>,
        value: serde_json::Value,
    ) -> Self {
        Self {
            memory_id: Uuid::new_v4().to_string(),
            tenant_id: tenant_id.into(),
            subject_id: subject_id.into(),
            agent_id: agent_id.into(),
            key: key.into(),
            value,
            created_at: Utc::now(),
        }
    }
}
