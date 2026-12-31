use std::time::Duration;

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    ContentPart, MALFORMED_TOOL_ARGS_KEY, Message, Model, ModelRequest, ModelResponse,
    ModelStreamChunk, ProviderErrorCode, RagoError, ResponseFormat, Role, TokenUsage,
    ToolCallRequest, ToolChoice,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::retry::{RetryPolicy, parse_retry_after};
use crate::schema::normalize_strict_json_schema;
use crate::scrub::{is_retryable_status, scrub_http_response, scrub_transport_error};

/// Extended thinking mode for Anthropic Claude models (supports Claude Opus 4.7+ `adaptive`
/// thinking as well as explicit `enabled` token budgets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicThinkingMode {
    Adaptive,
    Enabled { budget_tokens: u32 },
}

/// Configuration for the native Anthropic Messages API (`/v1/messages`) driver.
#[derive(Clone)]
pub struct AnthropicConfig {
    pub api_key: Zeroizing<String>,
    pub model_id: String,
    pub base_url: String,
    pub anthropic_version: String,
    pub thinking_budget_tokens: Option<u32>,
    pub thinking_mode: Option<AnthropicThinkingMode>,
    pub enable_prompt_caching: bool,
    pub retry: RetryPolicy,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub strict_tool_schemas: bool,
    pub http_client: Option<reqwest::Client>,
}

impl std::fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("anthropic_version", &self.anthropic_version)
            .field("thinking_budget_tokens", &self.thinking_budget_tokens)
            .field("enable_prompt_caching", &self.enable_prompt_caching)
            .finish_non_exhaustive()
    }
}

impl AnthropicConfig {
    pub fn new(api_key: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            api_key: Zeroizing::new(api_key.into()),
            model_id: model_id.into(),
            base_url: "https://api.anthropic.com".to_string(),
            anthropic_version: "2023-06-01".to_string(),
            thinking_budget_tokens: None,
            thinking_mode: None,
            enable_prompt_caching: true,
            retry: RetryPolicy::default(),
            timeout_secs: 120,
            connect_timeout_secs: 15,
            stream_idle_timeout_secs: 60,
            strict_tool_schemas: false,
            http_client: None,
        }
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    pub fn with_connect_timeout_secs(mut self, secs: u64) -> Self {
        self.connect_timeout_secs = secs;
        self
    }

    pub fn with_stream_idle_timeout_secs(mut self, secs: u64) -> Self {
        self.stream_idle_timeout_secs = secs;
        self
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_thinking_budget(mut self, budget_tokens: u32) -> Self {
        let clamped = budget_tokens.max(1024);
        self.thinking_budget_tokens = Some(clamped);
        self.thinking_mode = Some(AnthropicThinkingMode::Enabled {
            budget_tokens: clamped,
        });
        self
    }

    /// Enables Claude Opus 4.7+ adaptive thinking (`thinking: { type: "adaptive" }`) and
    /// automatically suppresses conflicting `temperature`/`top_p` sampling parameters.
    pub fn with_adaptive_thinking(mut self) -> Self {
        self.thinking_mode = Some(AnthropicThinkingMode::Adaptive);
        self.thinking_budget_tokens = None;
        self
    }

    pub fn with_prompt_caching(mut self, enabled: bool) -> Self {
        self.enable_prompt_caching = enabled;
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }
}

/// Native Anthropic Messages API (`/v1/messages`) driver supporting:
/// - Prompt caching (`cache_control: ephemeral`)
/// - Extended thinking (`thinking_delta` -> `ModelStreamChunk::ThinkingDelta`)
/// - Multimodal images (base64 & URL), strict tool schemas, tool use/results
/// - Exponential retry backoff, `CancellationToken`, and vendor-neutral error scrubbing.
#[derive(Clone)]
pub struct AnthropicMessagesModel {
    cfg: AnthropicConfig,
    client: reqwest::Client,
}

impl AnthropicMessagesModel {
    pub fn new(cfg: AnthropicConfig) -> Result<Self, RagoError> {
        let client = match cfg.http_client.clone() {
            Some(c) => c,
            None => reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
                .build()
                .map_err(|_| {
                    RagoError::provider(
                        ProviderErrorCode::UpstreamUnavailable,
                        "failed initializing model HTTP client",
                    )
                })?,
        };
        Ok(Self { cfg, client })
    }

    fn endpoint(&self) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        if base.ends_with("/v1/messages") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }

    fn build_payload(&self, req: &ModelRequest, stream: bool) -> Value {
        let model_id = if req.model_id.is_empty() {
            self.cfg.model_id.clone()
        } else {
            req.model_id.clone()
        };

        let mut system_blocks: Vec<Value> = Vec::new();
        if let Some(ref instr) = req.instructions
            && !instr.trim().is_empty()
        {
            let mut blk = json!({ "type": "text", "text": instr });
            if self.cfg.enable_prompt_caching
                && let Some(obj) = blk.as_object_mut()
            {
                obj.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
            }
            system_blocks.push(blk);
        }

        if matches!(req.response_format, Some(ResponseFormat::JsonObject)) {
            system_blocks.push(json!({
                "type": "text",
                "text": "Reply with a single valid JSON object only: no prose, no Markdown code fence."
            }));
        }

        let mut messages_json: Vec<Value> = Vec::new();
        for msg in &req.messages {
            if msg.role == Role::System {
                let text = msg.text_content();
                if !text.trim().is_empty() {
                    system_blocks.push(json!({ "type": "text", "text": text }));
                }
                continue;
            }
            if let Some(encoded) = encode_anthropic_message(msg) {
                messages_json.push(encoded);
            }
        }

        let max_tokens = req.max_output_tokens.unwrap_or(4096);
        let mut body = json!({
            "model": model_id,
            "max_tokens": max_tokens,
            "messages": messages_json,
            "stream": stream,
        });

        if let Some(obj) = body.as_object_mut() {
            if !system_blocks.is_empty() {
                obj.insert("system".to_string(), Value::Array(system_blocks));
            }
            let thinking_active =
                self.cfg.thinking_mode.is_some() || self.cfg.thinking_budget_tokens.is_some();
            if let Some(temp) = req.temperature
                && !thinking_active
            {
                obj.insert("temperature".to_string(), json!(temp));
            }
            if let Some(top_p) = req.top_p
                && !thinking_active
            {
                obj.insert("top_p".to_string(), json!(top_p));
            }
            if let Some(mode) = self.cfg.thinking_mode {
                match mode {
                    AnthropicThinkingMode::Adaptive => {
                        obj.insert("thinking".to_string(), json!({ "type": "adaptive" }));
                    }
                    AnthropicThinkingMode::Enabled { budget_tokens } => {
                        obj.insert(
                            "thinking".to_string(),
                            json!({ "type": "enabled", "budget_tokens": budget_tokens }),
                        );
                    }
                }
            } else if let Some(budget) = self.cfg.thinking_budget_tokens {
                obj.insert(
                    "thinking".to_string(),
                    json!({ "type": "enabled", "budget_tokens": budget }),
                );
            }
            // #110: Map structured_output / response_format to Anthropic native `output_config.format`!
            if let Some(ref fmt) = req.response_format {
                match fmt {
                    ResponseFormat::JsonSchema(spec) => {
                        let mut schema = spec.schema.clone();
                        if spec.strict {
                            normalize_strict_json_schema(&mut schema);
                        }
                        obj.insert(
                            "output_config".to_string(),
                            json!({
                                "format": {
                                    "type": "json_schema",
                                    "schema": schema
                                }
                            }),
                        );
                    }
                    // #124: the API only accepts schemas with `additionalProperties: false`, which
                    // cannot describe "any object"; `system` carries the instruction instead.
                    ResponseFormat::JsonObject => {}
                    ResponseFormat::Raw(raw) => {
                        obj.insert("output_config".to_string(), json!({ "format": raw }));
                    }
                }
            } else if let Some(ref spec) = req.structured_output {
                let mut schema = spec.schema.clone();
                if spec.strict {
                    normalize_strict_json_schema(&mut schema);
                }
                obj.insert(
                    "output_config".to_string(),
                    json!({
                        "format": {
                            "type": "json_schema",
                            "schema": schema
                        }
                    }),
                );
            }
            if !req.tools.is_empty() {
                let tools: Vec<Value> = req
                    .tools
                    .iter()
                    .map(|t| {
                        let mut schema = t.parameters_schema.clone();
                        if self.cfg.strict_tool_schemas {
                            normalize_strict_json_schema(&mut schema);
                        }
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": schema
                        })
                    })
                    .collect();
                obj.insert("tools".to_string(), Value::Array(tools));
                let parallel_off = req.parallel_tool_calls == Some(false);
                if req.tool_choice.is_some() || parallel_off {
                    let mut choice = match &req.tool_choice {
                        None | Some(ToolChoice::Auto) => json!({ "type": "auto" }),
                        Some(ToolChoice::None) => json!({ "type": "none" }),
                        Some(ToolChoice::Required) => json!({ "type": "any" }),
                        Some(ToolChoice::Tool { name }) => json!({ "type": "tool", "name": name }),
                    };
                    if parallel_off
                        && req.tool_choice != Some(ToolChoice::None)
                        && let Some(c) = choice.as_object_mut()
                    {
                        c.insert("disable_parallel_tool_use".to_string(), json!(true));
                    }
                    obj.insert("tool_choice".to_string(), choice);
                }
            }
            if let Some(ref extra) = req.extra_body {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        body
    }

    async fn send_with_retry(
        &self,
        payload: &Value,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, RagoError> {
        let url = self.endpoint();
        for attempt in 0..=self.cfg.retry.max_retries {
            if cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }
            let send_fut = self
                .client
                .post(&url)
                .header("x-api-key", self.cfg.api_key.as_str())
                .header("anthropic-version", &self.cfg.anthropic_version)
                .json(payload)
                .send();

            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err(RagoError::Cancelled),
                res = send_fut => match res {
                    Ok(r) => r,
                    Err(err) => {
                        if attempt < self.cfg.retry.max_retries {
                            if !self.cfg.retry.sleep_before_retry(attempt, cancel).await {
                                return Err(RagoError::Cancelled);
                            }
                            continue;
                        }
                        return Err(scrub_transport_error(&err));
                    }
                }
            };

            let status = resp.status().as_u16();
            if resp.status().is_success() {
                return Ok(resp);
            }
            let retry_after = parse_retry_after(resp.headers());
            if is_retryable_status(status)
                && attempt < self.cfg.retry.max_retries
                && !self.cfg.retry.retry_after_exceeds_limit(retry_after)
            {
                if !self
                    .cfg
                    .retry
                    .sleep_before_retry_with_hint(attempt, retry_after, cancel)
                    .await
                {
                    return Err(RagoError::Cancelled);
                }
                continue;
            }
            return Err(scrub_http_response("anthropic", resp).await);
        }
        Err(RagoError::provider(
            ProviderErrorCode::UpstreamUnavailable,
            "model backend retries exhausted",
        ))
    }
}

#[async_trait]
impl Model for AnthropicMessagesModel {
    fn provider_id(&self) -> &str {
        "anthropic"
    }

    fn model_id(&self) -> &str {
        &self.cfg.model_id
    }

    #[tracing::instrument(skip_all, fields(provider = "anthropic", model = %self.cfg.model_id))]
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        let payload = self.build_payload(&req, false);
        let cancel = CancellationToken::new();
        let resp = self.send_with_retry(&payload, &cancel).await?;
        let raw: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to decode model response payload",
            )
        })?;
        parse_anthropic_response(&raw)
    }

    #[tracing::instrument(skip_all, fields(provider = "anthropic", model = %self.cfg.model_id))]
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        let payload = self.build_payload(&req, true);
        let resp = self.send_with_retry(&payload, &cancel).await?;
        let byte_stream = resp.bytes_stream().eventsource();

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);
        let idle_timeout = Duration::from_secs(self.cfg.stream_idle_timeout_secs);
        tokio::spawn(async move {
            let mut stream = byte_stream;
            let mut active_tool_id: Option<String> = None;
            let mut active_tool_name: Option<String> = None;
            let mut active_tool_json = String::new();
            let mut active_thinking: Option<(String, String)> = None;
            let mut usage = TokenUsage::default();

            loop {
                let next_item = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(RagoError::Cancelled)).await;
                        break;
                    }
                    timed = tokio::time::timeout(idle_timeout, stream.next()) => match timed {
                        Ok(item) => item,
                        Err(_) => {
                            let _ = tx
                                .send(Err(RagoError::provider(
                                    ProviderErrorCode::Timeout,
                                    "model SSE stream idle timeout",
                                )))
                                .await;
                            return;
                        }
                    },
                };
                let Some(ev_res) = next_item else {
                    let _ = tx
                        .send(Err(RagoError::provider(
                            ProviderErrorCode::StreamInterrupted,
                            "model SSE stream terminated before message_stop",
                        )))
                        .await;
                    break;
                };
                let ev = match ev_res {
                    Ok(e) => e,
                    Err(_) => {
                        let _ = tx
                            .send(Err(RagoError::provider(
                                ProviderErrorCode::StreamInterrupted,
                                "model SSE stream interrupted",
                            )))
                            .await;
                        break;
                    }
                };
                let data = ev.data.trim();
                if data.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                let kind = val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(ev.event.as_str());

                match kind {
                    "message_start" => {
                        if let Some(u) = val.pointer("/message/usage") {
                            // #108: Include Anthropic prompt-caching tokens in prompt_tokens!
                            usage.prompt_tokens = extract_anthropic_input_tokens(u);
                            usage.total_tokens =
                                usage.prompt_tokens.saturating_add(usage.completion_tokens);
                        }
                    }
                    "content_block_start" => {
                        let block = val.get("content_block");
                        match block.and_then(|b| b.get("type")).and_then(Value::as_str) {
                            Some("thinking") => {
                                active_thinking = Some((String::new(), String::new()));
                            }
                            // #122: encrypted reasoning arrives complete and must be sent back.
                            Some("redacted_thinking") => {
                                if let Some(data) =
                                    block.and_then(|b| b.get("data")).and_then(Value::as_str)
                                    && tx
                                        .send(Ok(ModelStreamChunk::ThinkingBlock(
                                            ContentPart::RedactedThinking {
                                                data: data.to_string(),
                                            },
                                        )))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        if let Some(cb) = block
                            && cb.get("type").and_then(Value::as_str) == Some("tool_use")
                        {
                            active_tool_id = cb.get("id").and_then(Value::as_str).map(String::from);
                            active_tool_name =
                                cb.get("name").and_then(Value::as_str).map(String::from);
                            active_tool_json.clear();
                        }
                    }
                    "content_block_delta" => {
                        if let Some(delta) = val.get("delta") {
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                                        && !text.is_empty()
                                        && tx
                                            .send(Ok(ModelStreamChunk::TextDelta(text.to_string())))
                                            .await
                                            .is_err()
                                    {
                                        break;
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                        && let Some((text, _)) = &mut active_thinking
                                    {
                                        text.push_str(t);
                                    }
                                    if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                        && !t.is_empty()
                                        && tx
                                            .send(Ok(ModelStreamChunk::ThinkingDelta(
                                                t.to_string(),
                                            )))
                                            .await
                                            .is_err()
                                    {
                                        break;
                                    }
                                }
                                Some("signature_delta") => {
                                    // #107: Preserve cryptographic thinking signature for multi-turn
                                    // extended-thinking tool calls!
                                    if let Some(sig) =
                                        delta.get("signature").and_then(Value::as_str)
                                        && let Some((_, signature)) = &mut active_thinking
                                    {
                                        signature.push_str(sig);
                                    }
                                    if let Some(sig) =
                                        delta.get("signature").and_then(Value::as_str)
                                        && !sig.is_empty()
                                        && tx
                                            .send(Ok(ModelStreamChunk::ThinkingSignature(
                                                sig.to_string(),
                                            )))
                                            .await
                                            .is_err()
                                    {
                                        break;
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let Some(pj) =
                                        delta.get("partial_json").and_then(Value::as_str)
                                    {
                                        active_tool_json.push_str(pj);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_stop" => {
                        // #120, #121: hand over each block separately and unedited; the signature
                        // is only valid for the exact text it was issued with.
                        if let Some((text, signature)) = active_thinking.take()
                            && !signature.is_empty()
                            && tx
                                .send(Ok(ModelStreamChunk::ThinkingBlock(ContentPart::Thinking {
                                    text,
                                    signature: Some(signature),
                                })))
                                .await
                                .is_err()
                        {
                            break;
                        }
                        if let (Some(call_id), Some(name)) =
                            (active_tool_id.take(), active_tool_name.take())
                        {
                            // #109: Never silently replace malformed JSON tool arguments with `{}`!
                            // Empty string means zero-argument tool (`{}`); invalid non-empty JSON
                            // emits the recoverable sentinel so `Agent` sends an error ToolResult.
                            let raw = active_tool_json.trim();
                            let arguments: Value = if raw.is_empty() {
                                json!({})
                            } else {
                                match serde_json::from_str::<Value>(raw) {
                                    Ok(v) => v,
                                    Err(e) => json!({
                                        MALFORMED_TOOL_ARGS_KEY: format!("malformed JSON tool arguments: {e}")
                                    }),
                                }
                            };
                            active_tool_json.clear();
                            if tx
                                .send(Ok(ModelStreamChunk::ToolCall(ToolCallRequest {
                                    call_id,
                                    name,
                                    arguments,
                                })))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = val.pointer("/delta/stop_reason").and_then(Value::as_str)
                            && !sr.is_empty()
                        {
                            let _ = tx
                                .send(Ok(ModelStreamChunk::FinishReason(sr.to_string())))
                                .await;
                        }
                        if let Some(u) = val.get("usage") {
                            let delta_in = extract_anthropic_input_tokens(u);
                            if delta_in > 0 {
                                usage.prompt_tokens = delta_in;
                            }
                            if let Some(out) = u.get("output_tokens").and_then(Value::as_u64) {
                                usage.completion_tokens = out;
                            }
                            usage.total_tokens =
                                usage.prompt_tokens.saturating_add(usage.completion_tokens);
                        }
                    }
                    "message_stop" => {
                        let _ = tx.send(Ok(ModelStreamChunk::Usage(usage))).await;
                        let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
                        break;
                    }
                    "error" => {
                        let _ = tx
                            .send(Err(RagoError::provider(
                                ProviderErrorCode::UpstreamUnavailable,
                                "model stream reported upstream error",
                            )))
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        });

        let out_stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed();
        Ok(out_stream)
    }
}

fn encode_anthropic_message(msg: &Message) -> Option<Value> {
    let role = match msg.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => return None,
    };

    let mut blocks: Vec<Value> = Vec::new();
    for part in &msg.content {
        match part {
            ContentPart::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            ContentPart::RedactedThinking { data } => {
                blocks.push(json!({ "type": "redacted_thinking", "data": data }));
            }
            ContentPart::Thinking { text, signature }
                if !text.is_empty() || signature.is_some() =>
            {
                let mut b = json!({ "type": "thinking", "thinking": text });
                if let Some(sig) = signature
                    && let Some(obj) = b.as_object_mut()
                {
                    obj.insert("signature".to_string(), json!(sig));
                }
                blocks.push(b);
            }
            ContentPart::Image {
                url,
                base64,
                mime_type,
            } => {
                if let Some(b64) = base64 {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": mime_type,
                            "data": b64
                        }
                    }));
                } else if let Some(u) = url {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "url",
                            "url": u
                        }
                    }));
                }
            }
            ContentPart::File {
                filename,
                mime_type,
                base64,
                url,
            } => {
                if let Some(b64) = base64 {
                    blocks.push(json!({
                        "type": "document",
                        "title": filename,
                        "source": {
                            "type": "base64",
                            "media_type": mime_type,
                            "data": b64
                        }
                    }));
                } else if let Some(u) = url {
                    blocks.push(json!({
                        "type": "document",
                        "title": filename,
                        "source": {
                            "type": "url",
                            "url": u
                        }
                    }));
                }
            }
            ContentPart::ToolCall(tc) => {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": tc.call_id,
                    "name": tc.name,
                    "input": tc.arguments
                }));
            }
            ContentPart::ToolResult {
                call_id,
                output,
                is_error,
            } => {
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": output,
                    "is_error": is_error
                }));
            }
            _ => {}
        }
    }

    if blocks.is_empty() {
        return None;
    }
    Some(json!({
        "role": role,
        "content": blocks
    }))
}

fn parse_anthropic_response(raw: &Value) -> Result<ModelResponse, RagoError> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();

    if let Some(blocks) = raw.get("content").and_then(Value::as_array) {
        for blk in blocks {
            match blk.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = blk.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                Some("thinking") => {
                    if let Some(t) = blk.get("thinking").and_then(Value::as_str) {
                        thinking.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let call_id = blk
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = blk
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let arguments = blk.get("input").cloned().unwrap_or_else(|| json!({}));
                    tool_calls.push(ToolCallRequest {
                        call_id,
                        name,
                        arguments,
                    });
                }
                _ => {}
            }
        }
    }

    let prompt_tokens = raw
        .get("usage")
        .map(extract_anthropic_input_tokens)
        .unwrap_or(0);
    let completion_tokens = raw
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage = TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
    };

    Ok(ModelResponse {
        thinking: if thinking.is_empty() {
            None
        } else {
            Some(thinking)
        },
        text,
        tool_calls,
        usage,
    })
}

/// Computes total Anthropic input tokens including `cache_creation_input_tokens` and
/// `cache_read_input_tokens` so `BudgetTracker` and usage accounting never under-count (#108).
fn extract_anthropic_input_tokens(usage_obj: &Value) -> u64 {
    let base = usage_obj
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_create = usage_obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage_obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    base.saturating_add(cache_create).saturating_add(cache_read)
}
