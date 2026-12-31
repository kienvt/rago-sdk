#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod fallback;
pub mod registry;
pub mod retry;
pub mod schema;
pub mod scrub;
#[cfg(feature = "openai-compat")]
mod think_tags;

#[cfg(feature = "anthropic")]
pub mod anthropic;

#[cfg(feature = "gemini")]
pub mod gemini;

#[cfg(feature = "openai")]
pub mod openai;

#[cfg(feature = "openai-compat")]
pub mod openai_compat;

#[cfg(feature = "anthropic")]
pub use anthropic::{AnthropicConfig, AnthropicMessagesModel, AnthropicThinkingMode};
pub use fallback::FallbackModel;
#[cfg(feature = "gemini")]
pub use gemini::{GeminiConfig, GeminiEmbeddingModel, GeminiModel};
#[cfg(feature = "openai")]
pub use openai::{OpenAiConfig, OpenAiEmbeddingModel, OpenAiResponsesModel};
#[cfg(feature = "openai-compat")]
pub use openai_compat::{
    CompatApiMode, OpenAiCompatConfig, OpenAiCompatEmbeddingModel, OpenAiCompatModel,
};
pub use registry::{ApiKeyResolver, ModelFactory, ProviderRegistry};
pub use retry::{RetryPolicy, parse_retry_after};
pub use schema::{normalize_strict_json_schema, strip_null_optional_fields};
pub use scrub::{
    is_retryable_status, scrub_http_response, scrub_http_status, scrub_transport_error,
};
#[cfg(feature = "openai-compat")]
pub use think_tags::ThinkTagMode;
