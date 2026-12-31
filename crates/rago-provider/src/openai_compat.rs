use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use eventsource_stream::Eventsource;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    ContentPart, EmbeddingModel, MALFORMED_TOOL_ARGS_KEY, Message, Model, ModelRequest,
    ModelResponse, ModelStreamChunk, ProviderErrorCode, RagoError, ResponseFormat, Role,
    TokenUsage, ToolCallRequest, ToolChoice,
};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::retry::{RetryPolicy, parse_retry_after};
use crate::schema::normalize_strict_json_schema;
use crate::scrub::{is_retryable_status, scrub_http_response, scrub_transport_error};
use crate::think_tags::{ThinkTagMode, ThinkTagSplitter, split_think_tags};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompatApiMode {
    #[default]
    ChatCompletions,
}

#[derive(Clone)]
pub struct OpenAiCompatConfig {
    pub base_url: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub mode: CompatApiMode,
    /// Per-request timeout applied to non-streaming calls (`generate`, `embed`).
    pub timeout: Duration,
    /// TCP/TLS connection establishment timeout.
    pub connect_timeout: Duration,
    /// Idle timeout between consecutive SSE chunks on streaming calls (does not cap total stream length).
    pub stream_idle_timeout: Duration,
    /// Maximum silence before the first piece of output, so `FallbackModel` can switch backend
    /// early without shortening pauses allowed later in the answer (`None` = use
    /// `stream_idle_timeout`, #152).
    pub first_token_timeout: Option<Duration>,
    /// How reasoning mixed into `content` is separated from the answer (#131).
    pub think_tag_mode: ThinkTagMode,
    /// Sends `"stream_options": { "include_usage": true }` on streaming calls (default `true`).
    pub include_stream_usage: bool,
    /// Normalizes tool schemas for OpenAI strict mode (default `false` for OpenAI-compatible backends).
    pub strict_tool_schemas: bool,
    /// Uses `base_url` verbatim as the full endpoint URL without appending `/v1/...`.
    pub exact_endpoint_url: bool,
    /// Optional externally supplied `reqwest::Client` to share connection pools across models.
    pub http_client: Option<Client>,
    pub retry: RetryPolicy,
}

impl std::fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("base_url", &self.base_url)
            .field("model_id", &self.model_id)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("mode", &self.mode)
            .field("connect_timeout", &self.connect_timeout)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .field("first_token_timeout", &self.first_token_timeout)
            .field("think_tag_mode", &self.think_tag_mode)
            .field("include_stream_usage", &self.include_stream_usage)
            .field("strict_tool_schemas", &self.strict_tool_schemas)
            .field("exact_endpoint_url", &self.exact_endpoint_url)
            .finish()
    }
}

impl OpenAiCompatConfig {
    pub fn new(base_url: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model_id: model_id.into(),
            api_key: None,
            extra_headers: BTreeMap::new(),
            mode: CompatApiMode::ChatCompletions,
            timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(15),
            stream_idle_timeout: Duration::from_secs(60),
            first_token_timeout: None,
            think_tag_mode: ThinkTagMode::default(),
            include_stream_usage: true,
            strict_tool_schemas: false,
            exact_endpoint_url: false,
            http_client: None,
            retry: RetryPolicy::default(),
        }
    }

    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.insert(name.into(), value.into());
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    pub fn with_first_token_timeout(mut self, timeout: Duration) -> Self {
        self.first_token_timeout = Some(timeout);
        self
    }

    pub fn with_think_tag_mode(mut self, mode: ThinkTagMode) -> Self {
        self.think_tag_mode = mode;
        self
    }

    pub fn with_include_stream_usage(mut self, include: bool) -> Self {
        self.include_stream_usage = include;
        self
    }

    pub fn with_strict_tool_schemas(mut self, strict: bool) -> Self {
        self.strict_tool_schemas = strict;
        self
    }

    pub fn with_exact_endpoint_url(mut self, exact: bool) -> Self {
        self.exact_endpoint_url = exact;
        self
    }
}

/// OpenAI-compatible driver for vLLM, SGLang, Ollama, LiteLLM, and Azure OpenAI
/// supporting hybrid cloud/on-prem and 100% air-gapped local deployments.
pub struct OpenAiCompatModel {
    client: Client,
    config: OpenAiCompatConfig,
}

impl OpenAiCompatModel {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, RagoError> {
        let client = match config.http_client.clone() {
            Some(c) => c,
            None => Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(config.connect_timeout)
                .build()
                .map_err(|_| {
                    RagoError::provider(
                        ProviderErrorCode::UpstreamUnavailable,
                        "failed to initialize HTTP client",
                    )
                })?,
        };
        Ok(Self { client, config })
    }

    fn chat_completions_url(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if self.config.exact_endpoint_url || base.ends_with("/chat/completions") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    }

    async fn send_with_retry(
        &self,
        url: &str,
        body: &Value,
        cancel: &CancellationToken,
        per_request_timeout: Option<Duration>,
    ) -> Result<reqwest::Response, RagoError> {
        let mut attempt = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }

            let mut builder = self.client.post(url).json(body);
            if let Some(t) = per_request_timeout {
                builder = builder.timeout(t);
            }
            if let Some(key) = &self.config.api_key {
                builder = builder.bearer_auth(key);
            }
            for (k, v) in &self.config.extra_headers {
                builder = builder.header(k, v);
            }

            let send_fut = async {
                if per_request_timeout.is_some() {
                    builder.send().await.map_err(|e| scrub_transport_error(&e))
                } else {
                    match tokio::time::timeout(self.config.stream_idle_timeout, builder.send())
                        .await
                    {
                        Ok(Ok(r)) => Ok(r),
                        Ok(Err(e)) => Err(scrub_transport_error(&e)),
                        Err(_) => Err(RagoError::provider(
                            ProviderErrorCode::Timeout,
                            "model backend response headers timed out",
                        )),
                    }
                }
            };

            let resp_res = tokio::select! {
                _ = cancel.cancelled() => return Err(RagoError::Cancelled),
                res = send_fut => res,
            };

            match resp_res {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if resp.status().is_success() {
                        return Ok(resp);
                    }
                    let retry_after = parse_retry_after(resp.headers());
                    if is_retryable_status(status)
                        && attempt < self.config.retry.max_retries
                        && !self.config.retry.retry_after_exceeds_limit(retry_after)
                    {
                        if !self
                            .config
                            .retry
                            .sleep_before_retry_with_hint(attempt, retry_after, cancel)
                            .await
                        {
                            return Err(RagoError::Cancelled);
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    return Err(scrub_http_response("openai-compat", resp).await);
                }
                Err(err) => {
                    let retryable = matches!(
                        err,
                        RagoError::Provider {
                            code: ProviderErrorCode::Timeout
                                | ProviderErrorCode::UpstreamUnavailable,
                            ..
                        }
                    );
                    if retryable && attempt < self.config.retry.max_retries {
                        if !self.config.retry.sleep_before_retry(attempt, cancel).await {
                            return Err(RagoError::Cancelled);
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }
}

fn build_chat_completions_payload(
    req: &ModelRequest,
    default_model: &str,
    stream: bool,
    include_stream_usage: bool,
    strict_tool_schemas: bool,
) -> Value {
    let model = if req.model_id.trim().is_empty() {
        default_model
    } else {
        req.model_id.as_str()
    };

    let mut messages = Vec::new();
    if let Some(inst) = &req.instructions
        && !inst.trim().is_empty()
    {
        messages.push(json!({ "role": "system", "content": inst }));
    }
    for msg in &req.messages {
        encode_message_for_chat(msg, &mut messages);
    }

    let mut payload = json!({
        "model": model,
        "messages": messages,
        "stream": stream,
    });

    if let Some(obj) = payload.as_object_mut() {
        if stream && include_stream_usage {
            obj.insert(
                "stream_options".to_string(),
                json!({ "include_usage": true }),
            );
        }
        if let Some(temp) = req.temperature {
            obj.insert("temperature".to_string(), json!(temp));
        }
        if let Some(max_tokens) = req.max_output_tokens {
            obj.insert("max_tokens".to_string(), json!(max_tokens));
        }
        if let Some(top_p) = req.top_p {
            obj.insert("top_p".to_string(), json!(top_p));
        }
        if let Some(fp) = req.frequency_penalty {
            obj.insert("frequency_penalty".to_string(), json!(fp));
        }
        if let Some(pp) = req.presence_penalty {
            obj.insert("presence_penalty".to_string(), json!(pp));
        }
        if let Some(ref effort) = req.reasoning_effort
            && !effort.trim().is_empty()
        {
            obj.insert("reasoning_effort".to_string(), json!(effort));
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut params = t.parameters_schema.clone();
                    if strict_tool_schemas {
                        normalize_strict_json_schema(&mut params);
                    }
                    let mut func = json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": params,
                    });
                    if strict_tool_schemas && let Some(fobj) = func.as_object_mut() {
                        fobj.insert("strict".to_string(), Value::Bool(true));
                    }
                    json!({
                        "type": "function",
                        "function": func,
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools));
            if let Some(choice) = &req.tool_choice {
                obj.insert(
                    "tool_choice".to_string(),
                    match choice {
                        ToolChoice::Auto => json!("auto"),
                        ToolChoice::None => json!("none"),
                        ToolChoice::Required => json!("required"),
                        ToolChoice::Tool { name } => {
                            json!({ "type": "function", "function": { "name": name } })
                        }
                    },
                );
            }
            if let Some(parallel) = req.parallel_tool_calls {
                obj.insert("parallel_tool_calls".to_string(), json!(parallel));
            }
        }
        if let Some(ref fmt) = req.response_format {
            match fmt {
                ResponseFormat::JsonObject => {
                    obj.insert(
                        "response_format".to_string(),
                        json!({ "type": "json_object" }),
                    );
                }
                ResponseFormat::Raw(raw) => {
                    obj.insert("response_format".to_string(), raw.clone());
                }
                ResponseFormat::JsonSchema(structured) => {
                    let mut schema = structured.schema.clone();
                    if structured.strict {
                        normalize_strict_json_schema(&mut schema);
                    }
                    obj.insert(
                        "response_format".to_string(),
                        json!({
                            "type": "json_schema",
                            "json_schema": {
                                "name": structured.name,
                                "strict": structured.strict,
                                "schema": schema,
                            }
                        }),
                    );
                }
            }
        } else if let Some(structured) = &req.structured_output {
            let mut schema = structured.schema.clone();
            if structured.strict {
                normalize_strict_json_schema(&mut schema);
            }
            obj.insert(
                "response_format".to_string(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": structured.name,
                        "strict": structured.strict,
                        "schema": schema,
                    }
                }),
            );
        }
        if let Some(ref extra) = req.extra_body {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
    }

    payload
}

fn encode_message_for_chat(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::System => out.push(json!({ "role": "system", "content": msg.text_content() })),
        Role::User => {
            let has_multimodal = msg
                .content
                .iter()
                .any(|p| matches!(p, ContentPart::Image { .. } | ContentPart::File { .. }));
            if !has_multimodal {
                out.push(json!({ "role": "user", "content": msg.text_content() }));
            } else {
                let mut parts = Vec::new();
                for part in &msg.content {
                    match part {
                        ContentPart::Text { text } => {
                            parts.push(json!({ "type": "text", "text": text }));
                        }
                        ContentPart::Image {
                            url,
                            base64,
                            mime_type,
                        } => {
                            if let Some(u) = url {
                                parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": u }
                                }));
                            } else if let Some(b64) = base64 {
                                let data_uri = format!("data:{mime_type};base64,{b64}");
                                parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": data_uri }
                                }));
                            }
                        }
                        ContentPart::File {
                            filename,
                            mime_type,
                            base64,
                            url,
                        } => {
                            // #102: Preserve actual file payloads instead of silently dropping them!
                            if let Some(b64) = base64 {
                                let is_text = mime_type.starts_with("text/")
                                    || mime_type == "application/json"
                                    || mime_type == "application/xml"
                                    || mime_type == "application/x-yaml";
                                if is_text
                                    && let Ok(decoded_bytes) =
                                        base64::engine::general_purpose::STANDARD.decode(b64)
                                    && let Ok(decoded_str) = String::from_utf8(decoded_bytes)
                                {
                                    parts.push(json!({
                                        "type": "text",
                                        "text": format!("[Attached file: {filename} ({mime_type})]\n{decoded_str}")
                                    }));
                                } else {
                                    parts.push(json!({
                                        "type": "file",
                                        "file": {
                                            "filename": filename,
                                            "file_data": format!("data:{mime_type};base64,{b64}")
                                        }
                                    }));
                                }
                            } else if let Some(u) = url {
                                parts.push(json!({
                                    "type": "text",
                                    "text": format!("[Attached file: {filename} ({mime_type}) URL: {u}]")
                                }));
                            } else {
                                parts.push(json!({
                                    "type": "text",
                                    "text": format!("[Attached file: {filename} ({mime_type})]")
                                }));
                            }
                        }
                        ContentPart::Thinking { .. }
                        | ContentPart::RedactedThinking { .. }
                        | ContentPart::ToolCall(_)
                        | ContentPart::ToolResult { .. } => {}
                    }
                }
                out.push(json!({ "role": "user", "content": parts }));
            }
        }
        Role::Assistant => {
            let text = msg.text_content();
            let mut tool_calls = Vec::new();
            for part in &msg.content {
                if let ContentPart::ToolCall(tc) = part {
                    let args_str =
                        serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string());
                    tool_calls.push(json!({
                        "id": tc.call_id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": args_str,
                        }
                    }));
                }
            }
            let mut item = json!({ "role": "assistant" });
            if let Some(obj) = item.as_object_mut() {
                // #101: Always include `"content": ""` when neither text nor tool_calls are present
                // so OpenAI/vLLM never reject `{"role": "assistant"}` with HTTP 400!
                if !text.is_empty() || tool_calls.is_empty() {
                    obj.insert("content".to_string(), json!(text));
                }
                if !tool_calls.is_empty() {
                    obj.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
            }
            out.push(item);
        }
        Role::Tool => {
            for part in &msg.content {
                if let ContentPart::ToolResult {
                    call_id, output, ..
                } = part
                {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": output,
                    }));
                }
            }
        }
    }
}

fn parse_chat_usage(val: Option<&Value>) -> TokenUsage {
    let Some(u) = val else {
        return TokenUsage::default();
    };
    let prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let completion_tokens = u
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = u
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));

    TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    }
}

#[derive(Debug, Default)]
struct PendingChatCall {
    call_id: String,
    name: String,
    arguments_buf: String,
}

#[async_trait]
impl Model for OpenAiCompatModel {
    fn provider_id(&self) -> &str {
        "openai-compat"
    }

    fn model_id(&self) -> &str {
        &self.config.model_id
    }

    #[tracing::instrument(skip_all, fields(provider = "openai-compat"))]
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        let url = self.chat_completions_url();
        let payload = build_chat_completions_payload(
            &req,
            &self.config.model_id,
            false,
            false,
            self.config.strict_tool_schemas,
        );
        let cancel = CancellationToken::new();
        let resp = self
            .send_with_retry(&url, &payload, &cancel, Some(self.config.timeout))
            .await?;
        let body: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to parse compatible backend JSON response",
            )
        })?;

        let choice_msg = body
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("message"));

        let content = choice_msg
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        let thinking = choice_msg
            .and_then(|m| m.get("reasoning_content").or_else(|| m.get("reasoning")))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (thinking, text) = match thinking {
            Some(native) => (Some(native), content.to_string()),
            None => {
                let (reasoning, answer) = split_think_tags(self.config.think_tag_mode, content);
                ((!reasoning.is_empty()).then_some(reasoning), answer)
            }
        };

        let mut tool_calls = Vec::new();
        if let Some(calls) = choice_msg
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
        {
            for tc in calls {
                let call_id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let func = tc.get("function");
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let raw_args = func
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                // #99: Carry malformed JSON tool arguments as a recoverable sentinel so `Agent`
                // returns a corrective ToolResult error back to the model instead of aborting!
                let arguments = match serde_json::from_str::<Value>(raw_args) {
                    Ok(v) => v,
                    Err(e) => json!({
                        MALFORMED_TOOL_ARGS_KEY: format!("malformed JSON tool arguments: {e}")
                    }),
                };
                tool_calls.push(ToolCallRequest {
                    call_id,
                    name,
                    arguments,
                });
            }
        }

        Ok(ModelResponse {
            text,
            thinking,
            tool_calls,
            usage: parse_chat_usage(body.get("usage")),
        })
    }

    #[tracing::instrument(skip_all, fields(provider = "openai-compat"))]
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        let url = self.chat_completions_url();
        let payload = build_chat_completions_payload(
            &req,
            &self.config.model_id,
            true,
            self.config.include_stream_usage,
            self.config.strict_tool_schemas,
        );
        let resp = self.send_with_retry(&url, &payload, &cancel, None).await?;

        let (tx, rx) = mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);
        let byte_stream = resp.bytes_stream();
        let idle_timeout = self.config.stream_idle_timeout;
        let first_token_timeout = self.config.first_token_timeout.unwrap_or(idle_timeout);
        let mut splitter = ThinkTagSplitter::new(self.config.think_tag_mode);

        tokio::spawn(async move {
            let mut event_stream = byte_stream.eventsource();
            let mut pending_calls: HashMap<u64, PendingChatCall> = HashMap::new();
            let mut saw_done = false;
            let mut last_finish_reason: Option<String> = None;
            let mut last_usage: Option<TokenUsage> = None;
            // Role-only and empty chunks must not reset the first-token clock.
            let first_token_deadline = tokio::time::Instant::now() + first_token_timeout;
            let mut got_output = false;

            loop {
                let wait = if got_output {
                    idle_timeout
                } else {
                    first_token_deadline.saturating_duration_since(tokio::time::Instant::now())
                };
                let next_evt = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(RagoError::Cancelled)).await;
                        return;
                    }
                    timed = tokio::time::timeout(wait, event_stream.next()) => match timed {
                        Ok(evt) => evt,
                        Err(_) => {
                            let _ = tx
                                .send(Err(RagoError::provider(
                                    ProviderErrorCode::Timeout,
                                    "compatible backend SSE stream idle timeout",
                                )))
                                .await;
                            return;
                        }
                    },
                };

                let Some(evt_res) = next_evt else {
                    break;
                };

                let event = match evt_res {
                    Ok(e) => e,
                    Err(_) => {
                        let _ = tx
                            .send(Err(RagoError::provider(
                                ProviderErrorCode::StreamInterrupted,
                                "compatible backend stream interrupted",
                            )))
                            .await;
                        return;
                    }
                };

                if event.event.eq_ignore_ascii_case("error") {
                    let _ = tx
                        .send(Err(RagoError::provider(
                            ProviderErrorCode::UpstreamUnavailable,
                            "compatible backend returned an error event during stream",
                        )))
                        .await;
                    return;
                }

                let trimmed = event.data.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "[DONE]" {
                    saw_done = true;
                    break;
                }

                let Ok(data) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                if data.get("error").is_some_and(|e| !e.is_null()) {
                    let _ = tx
                        .send(Err(RagoError::provider(
                            ProviderErrorCode::UpstreamUnavailable,
                            "compatible backend returned an error payload during stream",
                        )))
                        .await;
                    return;
                }

                // #100: Overwrite with latest cumulative usage chunk and emit ONCE at stream end
                // so providers reporting running totals on multiple SSE frames never over-count!
                if let Some(usage) = data.get("usage")
                    && !usage.is_null()
                {
                    last_usage = Some(parse_chat_usage(Some(usage)));
                }

                if let Some(choice) = data
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                {
                    if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str)
                        && !fr.is_empty()
                    {
                        last_finish_reason = Some(fr.to_string());
                        if tx
                            .send(Ok(ModelStreamChunk::FinishReason(fr.to_string())))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }

                    if let Some(delta) = choice.get("delta") {
                        if let Some(reasoning) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(Value::as_str)
                            && !reasoning.is_empty()
                        {
                            got_output = true;
                            splitter.saw_native_reasoning();
                            if tx
                                .send(Ok(ModelStreamChunk::ThinkingDelta(reasoning.to_string())))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }

                        if let Some(content) = delta.get("content").and_then(Value::as_str)
                            && !content.is_empty()
                        {
                            got_output = true;
                            for chunk in splitter.push(content) {
                                if tx.send(Ok(chunk)).await.is_err() {
                                    return;
                                }
                            }
                        }

                        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                            got_output = true;
                            for tc in calls {
                                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                                let entry = pending_calls.entry(idx).or_default();
                                if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                    entry.call_id = id.to_string();
                                }
                                if let Some(func) = tc.get("function") {
                                    if let Some(name) = func.get("name").and_then(Value::as_str) {
                                        entry.name.push_str(name);
                                    }
                                    if let Some(args) =
                                        func.get("arguments").and_then(Value::as_str)
                                    {
                                        entry.arguments_buf.push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !saw_done && last_finish_reason.is_none() {
                let _ = tx
                    .send(Err(RagoError::provider(
                        ProviderErrorCode::StreamInterrupted,
                        "compatible backend stream terminated before [DONE] or finish_reason",
                    )))
                    .await;
                return;
            }

            for chunk in splitter.finish() {
                if tx.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }

            // Flush accumulated tool calls in deterministic index order.
            let mut indices: Vec<u64> = pending_calls.keys().copied().collect();
            indices.sort_unstable();
            for idx in indices {
                if let Some(call) = pending_calls.remove(&idx) {
                    let raw = if call.arguments_buf.is_empty() {
                        "{}"
                    } else {
                        call.arguments_buf.as_str()
                    };
                    // #99: On malformed JSON arguments, emit a recoverable sentinel ToolCallRequest
                    // so `Agent` feeds a corrective error ToolResult back to the model!
                    let arguments = match serde_json::from_str::<Value>(raw) {
                        Ok(args) => args,
                        Err(e) => json!({
                            MALFORMED_TOOL_ARGS_KEY: format!("malformed JSON tool arguments: {e}")
                        }),
                    };
                    if tx
                        .send(Ok(ModelStreamChunk::ToolCall(ToolCallRequest {
                            call_id: call.call_id,
                            name: call.name,
                            arguments,
                        })))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }

            if let Some(u) = last_usage
                && tx.send(Ok(ModelStreamChunk::Usage(u))).await.is_err()
            {
                return;
            }
            let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
        });

        let stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        Ok(stream.boxed())
    }
}

/// OpenAI-compatible embeddings client (`/v1/embeddings`) for local & on-prem servers
/// such as Ollama, vLLM, HuggingFace TEI (`bge-m3-vi`), and LiteLLM.
pub struct OpenAiCompatEmbeddingModel {
    client: Client,
    config: OpenAiCompatConfig,
    dimensions: Option<usize>,
}

impl OpenAiCompatEmbeddingModel {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, RagoError> {
        let client = match config.http_client.clone() {
            Some(c) => c,
            None => Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(config.connect_timeout)
                .timeout(config.timeout)
                .build()
                .map_err(|_| {
                    RagoError::provider(
                        ProviderErrorCode::UpstreamUnavailable,
                        "failed to initialize embedding HTTP client",
                    )
                })?,
        };
        Ok(Self {
            client,
            config,
            dimensions: None,
        })
    }

    pub fn with_dimensions(mut self, dims: usize) -> Self {
        self.dimensions = Some(dims);
        self
    }

    fn embeddings_url(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if self.config.exact_endpoint_url || base.ends_with("/embeddings") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/embeddings")
        } else {
            format!("{base}/v1/embeddings")
        }
    }
}

#[async_trait]
impl EmbeddingModel for OpenAiCompatEmbeddingModel {
    fn provider_id(&self) -> &str {
        "openai-compat"
    }

    fn model_id(&self) -> &str {
        &self.config.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    #[tracing::instrument(skip_all, fields(provider = "openai-compat", batch = texts.len()))]
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = self.embeddings_url();
        let mut payload = json!({
            "model": self.config.model_id,
            "input": texts,
        });
        if let Some(dims) = self.dimensions
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("dimensions".to_string(), json!(dims));
        }

        let cancel = CancellationToken::new();
        let mut attempt = 0u32;
        let resp = loop {
            let mut builder = self.client.post(&url).json(&payload);
            if let Some(key) = &self.config.api_key {
                builder = builder.bearer_auth(key);
            }
            for (k, v) in &self.config.extra_headers {
                builder = builder.header(k, v);
            }
            match builder.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if resp.status().is_success() {
                        break resp;
                    }
                    let retry_after = parse_retry_after(resp.headers());
                    if is_retryable_status(status)
                        && attempt < self.config.retry.max_retries
                        && !self.config.retry.retry_after_exceeds_limit(retry_after)
                    {
                        if !self
                            .config
                            .retry
                            .sleep_before_retry_with_hint(attempt, retry_after, &cancel)
                            .await
                        {
                            return Err(RagoError::Cancelled);
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    return Err(scrub_http_response("openai-compat-embed", resp).await);
                }
                Err(err) => {
                    let retryable = err.is_timeout() || err.is_connect();
                    if retryable && attempt < self.config.retry.max_retries {
                        if !self.config.retry.sleep_before_retry(attempt, &cancel).await {
                            return Err(RagoError::Cancelled);
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                    return Err(scrub_transport_error(&err));
                }
            }
        };

        let body: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to parse compatible embedding response",
            )
        })?;
        let data = body.get("data").and_then(Value::as_array).ok_or_else(|| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "missing data array in compatible embedding response",
            )
        })?;

        let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
        for (fallback_idx, item) in data.iter().enumerate() {
            let idx = item
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(fallback_idx);
            let vec_vals = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RagoError::provider(
                        ProviderErrorCode::InvalidResponse,
                        "missing embedding vector in compatible response",
                    )
                })?;
            let mut out_vec = Vec::with_capacity(vec_vals.len());
            for v in vec_vals {
                let f = v.as_f64().ok_or_else(|| {
                    RagoError::provider(
                        ProviderErrorCode::InvalidResponse,
                        "non-numeric embedding value in compatible response",
                    )
                })?;
                out_vec.push(f as f32);
            }
            indexed.push((idx, out_vec));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, v)| v).collect())
    }
}
