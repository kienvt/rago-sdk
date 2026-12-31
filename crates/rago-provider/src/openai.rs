use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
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
use crate::scrub::{
    is_retryable_status, scrub_http_response, scrub_http_status, scrub_transport_error,
};

const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";

#[derive(Clone)]
pub struct OpenAiConfig {
    pub api_key: String,
    pub base_url: String,
    pub model_id: String,
    /// Per-request timeout applied to non-streaming calls (`generate`, `embed`).
    pub timeout: Duration,
    /// TCP/TLS connection timeout.
    pub connect_timeout: Duration,
    /// Idle timeout between SSE chunks on streaming calls (no whole-stream cap).
    pub stream_idle_timeout: Duration,
    /// Normalize tool schemas for OpenAI strict mode (default `true` for Responses API).
    pub strict_tool_schemas: bool,
    /// Optional externally supplied `reqwest::Client` to share connection pools.
    pub http_client: Option<Client>,
    pub retry: RetryPolicy,
}

impl std::fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiConfig")
            .field("api_key", &"[REDACTED]")
            .field("base_url", &self.base_url)
            .field("model_id", &self.model_id)
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .field("strict_tool_schemas", &self.strict_tool_schemas)
            .finish()
    }
}

impl OpenAiConfig {
    pub fn new(api_key: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: DEFAULT_OPENAI_BASE_URL.to_string(),
            model_id: model_id.into(),
            timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(15),
            stream_idle_timeout: Duration::from_secs(60),
            strict_tool_schemas: true,
            http_client: None,
            retry: RetryPolicy::default(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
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

    pub fn with_strict_tool_schemas(mut self, strict: bool) -> Self {
        self.strict_tool_schemas = strict;
        self
    }
}

/// Default OpenAI Responses API (`/v1/responses`) driver.
pub struct OpenAiResponsesModel {
    client: Client,
    config: OpenAiConfig,
}

impl OpenAiResponsesModel {
    pub fn new(config: OpenAiConfig) -> Result<Self, RagoError> {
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

    fn endpoint(&self, path: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if let Some(rest) = path.strip_prefix("/v1")
            && base.ends_with("/v1")
        {
            return format!("{base}{rest}");
        }
        format!("{base}{path}")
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

            let mut req_builder = self
                .client
                .post(url)
                .bearer_auth(&self.config.api_key)
                .json(body);
            if let Some(t) = per_request_timeout {
                req_builder = req_builder.timeout(t);
            }

            let req_fut = async {
                if per_request_timeout.is_some() {
                    req_builder
                        .send()
                        .await
                        .map_err(|e| scrub_transport_error(&e))
                } else {
                    match tokio::time::timeout(self.config.stream_idle_timeout, req_builder.send())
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
                res = req_fut => res,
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
                    return Err(scrub_http_response("openai", resp).await);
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

pub(crate) fn build_responses_payload_with_opts(
    req: &ModelRequest,
    default_model: &str,
    stream: bool,
    strict_tool_schemas: bool,
) -> Value {
    let model = if req.model_id.trim().is_empty() {
        default_model
    } else {
        req.model_id.as_str()
    };

    let mut input_items = Vec::new();
    for msg in &req.messages {
        encode_message_for_responses(msg, &mut input_items);
    }

    let mut payload = json!({
        "model": model,
        "input": input_items,
        "stream": stream,
    });

    if let Some(obj) = payload.as_object_mut() {
        if let Some(instructions) = &req.instructions
            && !instructions.trim().is_empty()
        {
            obj.insert("instructions".to_string(), json!(instructions));
        }
        if let Some(temp) = req.temperature {
            obj.insert("temperature".to_string(), json!(temp));
        }
        if let Some(max_tokens) = req.max_output_tokens {
            obj.insert("max_output_tokens".to_string(), json!(max_tokens));
        }
        if let Some(top_p) = req.top_p {
            obj.insert("top_p".to_string(), json!(top_p));
        }
        if let Some(ref effort) = req.reasoning_effort
            && !effort.trim().is_empty()
        {
            obj.insert("reasoning".to_string(), json!({ "effort": effort }));
        }
        if let Some(cache_key) = &req.prompt_cache_key
            && !cache_key.trim().is_empty()
        {
            obj.insert("prompt_cache_key".to_string(), json!(cache_key));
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
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "strict": strict_tool_schemas,
                        "parameters": params,
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools));
            obj.insert(
                "tool_choice".to_string(),
                match &req.tool_choice {
                    None | Some(ToolChoice::Auto) => json!("auto"),
                    Some(ToolChoice::None) => json!("none"),
                    Some(ToolChoice::Required) => json!("required"),
                    Some(ToolChoice::Tool { name }) => json!({ "type": "function", "name": name }),
                },
            );
            if let Some(parallel) = req.parallel_tool_calls {
                obj.insert("parallel_tool_calls".to_string(), json!(parallel));
            }
        }

        if let Some(ref fmt) = req.response_format {
            match fmt {
                ResponseFormat::JsonObject => {
                    obj.insert(
                        "text".to_string(),
                        json!({ "format": { "type": "json_object" } }),
                    );
                }
                ResponseFormat::Raw(raw) => {
                    obj.insert("text".to_string(), json!({ "format": raw }));
                }
                ResponseFormat::JsonSchema(structured) => {
                    let mut schema = structured.schema.clone();
                    if structured.strict {
                        normalize_strict_json_schema(&mut schema);
                    }
                    obj.insert(
                        "text".to_string(),
                        json!({
                            "format": {
                                "type": "json_schema",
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
                "text".to_string(),
                json!({
                    "format": {
                        "type": "json_schema",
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

fn encode_message_for_responses(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::System => {
            let text = msg.text_content();
            if !text.is_empty() {
                out.push(json!({
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": text }]
                }));
            }
        }
        Role::User => {
            let mut parts = Vec::new();
            for part in &msg.content {
                match part {
                    ContentPart::Text { text } => {
                        parts.push(json!({ "type": "input_text", "text": text }));
                    }
                    ContentPart::Image {
                        url,
                        base64,
                        mime_type,
                    } => {
                        if let Some(u) = url {
                            parts.push(json!({ "type": "input_image", "image_url": u }));
                        } else if let Some(b64) = base64 {
                            let data_uri = format!("data:{mime_type};base64,{b64}");
                            parts.push(json!({ "type": "input_image", "image_url": data_uri }));
                        }
                    }
                    ContentPart::File {
                        filename,
                        mime_type,
                        base64,
                        url,
                    } => {
                        if let Some(b64) = base64 {
                            let file_data = format!("data:{mime_type};base64,{b64}");
                            parts.push(json!({
                                "type": "input_file",
                                "filename": filename,
                                "file_data": file_data,
                            }));
                        } else if let Some(u) = url {
                            parts.push(json!({
                                "type": "input_file",
                                "filename": filename,
                                "file_url": u,
                            }));
                        }
                    }
                    ContentPart::Thinking { .. }
                    | ContentPart::RedactedThinking { .. }
                    | ContentPart::ToolCall(_)
                    | ContentPart::ToolResult { .. } => {}
                }
            }
            if parts.is_empty() {
                parts.push(json!({ "type": "input_text", "text": "" }));
            }
            out.push(json!({
                "role": "user",
                "content": parts
            }));
        }
        Role::Assistant => {
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            for part in &msg.content {
                match part {
                    ContentPart::Text { text } => {
                        if !text.is_empty() {
                            text_parts.push(json!({ "type": "output_text", "text": text }));
                        }
                    }
                    ContentPart::ToolCall(tc) => tool_calls.push(tc),
                    ContentPart::Thinking { .. }
                    | ContentPart::RedactedThinking { .. }
                    | ContentPart::Image { .. }
                    | ContentPart::File { .. }
                    | ContentPart::ToolResult { .. } => {}
                }
            }
            if !text_parts.is_empty() {
                out.push(json!({
                    "role": "assistant",
                    "content": text_parts
                }));
            }
            for tc in tool_calls {
                let args_str =
                    serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string());
                out.push(json!({
                    "type": "function_call",
                    "call_id": tc.call_id,
                    "name": tc.name,
                    "arguments": args_str,
                }));
            }
        }
        Role::Tool => {
            for part in &msg.content {
                if let ContentPart::ToolResult {
                    call_id, output, ..
                } = part
                {
                    out.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output,
                    }));
                }
            }
        }
    }
}

pub(crate) fn parse_responses_body(body: &Value) -> Result<ModelResponse, RagoError> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();

    if let Some(outputs) = body.get("output").and_then(Value::as_array) {
        for item in outputs {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
            match item_type {
                "reasoning" => {
                    if let Some(summaries) = item.get("summary").and_then(Value::as_array) {
                        for s in summaries {
                            if let Some(t) = s.get("text").and_then(Value::as_str) {
                                thinking.push_str(t);
                            }
                        }
                    }
                }
                "message" => {
                    if let Some(contents) = item.get("content").and_then(Value::as_array) {
                        for c in contents {
                            if let Some(t) = c.get("text").and_then(Value::as_str) {
                                text.push_str(t);
                            }
                        }
                    }
                }
                "function_call" => {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let raw_args = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let arguments = serde_json::from_str::<Value>(raw_args).map_err(|_| {
                        RagoError::provider(
                            ProviderErrorCode::InvalidResponse,
                            "invalid tool arguments returned by model backend",
                        )
                    })?;
                    tool_calls.push(ToolCallRequest {
                        call_id,
                        name,
                        arguments,
                    });
                }
                _ => {}
            }
        }
    } else if let Some(output_text) = body.get("output_text").and_then(Value::as_str) {
        text.push_str(output_text);
    }

    let usage = parse_responses_usage(body.get("usage"));

    Ok(ModelResponse {
        text,
        thinking: (!thinking.is_empty()).then_some(thinking),
        tool_calls,
        usage,
    })
}

fn parse_responses_usage(val: Option<&Value>) -> TokenUsage {
    let Some(u) = val else {
        return TokenUsage::default();
    };
    let prompt_tokens = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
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
struct PendingFunctionCall {
    call_id: String,
    name: String,
    arguments_buf: String,
}

#[async_trait]
impl Model for OpenAiResponsesModel {
    fn provider_id(&self) -> &str {
        "openai"
    }

    fn model_id(&self) -> &str {
        &self.config.model_id
    }

    #[tracing::instrument(skip_all, fields(provider = "openai"))]
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        let url = self.endpoint("/v1/responses");
        let payload = build_responses_payload_with_opts(
            &req,
            &self.config.model_id,
            false,
            self.config.strict_tool_schemas,
        );
        let cancel = CancellationToken::new();
        let resp = self
            .send_with_retry(&url, &payload, &cancel, Some(self.config.timeout))
            .await?;
        let json_body: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to parse model backend JSON response",
            )
        })?;
        parse_responses_body(&json_body)
    }

    #[tracing::instrument(skip_all, fields(provider = "openai"))]
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        let url = self.endpoint("/v1/responses");
        let payload = build_responses_payload_with_opts(
            &req,
            &self.config.model_id,
            true,
            self.config.strict_tool_schemas,
        );
        let resp = self.send_with_retry(&url, &payload, &cancel, None).await?;

        let (tx, rx) = mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);
        let byte_stream = resp.bytes_stream();
        let idle_timeout = self.config.stream_idle_timeout;

        tokio::spawn(async move {
            let mut event_stream = byte_stream.eventsource();
            let mut pending_calls: HashMap<String, PendingFunctionCall> = HashMap::new();
            let mut emitted_done = false;

            loop {
                let next_evt = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(RagoError::Cancelled)).await;
                        return;
                    }
                    timed = tokio::time::timeout(idle_timeout, event_stream.next()) => match timed {
                        Ok(evt) => evt,
                        Err(_) => {
                            let _ = tx
                                .send(Err(RagoError::provider(
                                    ProviderErrorCode::Timeout,
                                    "model backend SSE stream idle timeout",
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
                                "model backend stream interrupted",
                            )))
                            .await;
                        return;
                    }
                };

                if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
                    continue;
                }

                let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
                    continue;
                };

                let evt_type = data
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(event.event.as_str());

                match evt_type {
                    "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                        if let Some(delta) = data.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                            && tx
                                .send(Ok(ModelStreamChunk::ThinkingDelta(delta.to_string())))
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                    "response.output_text.delta" | "response.text.delta" => {
                        if let Some(delta) = data.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                            && tx
                                .send(Ok(ModelStreamChunk::TextDelta(delta.to_string())))
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                    "response.output_item.added" => {
                        if let Some(item) = data.get("item")
                            && item.get("type").and_then(Value::as_str) == Some("function_call")
                        {
                            let key = item
                                .get("id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .or_else(|| {
                                    data.get("output_index")
                                        .and_then(Value::as_u64)
                                        .map(|i| i.to_string())
                                })
                                .unwrap_or_else(|| "0".to_string());

                            let call_id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let initial_args = item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();

                            pending_calls.insert(
                                key,
                                PendingFunctionCall {
                                    call_id,
                                    name,
                                    arguments_buf: initial_args,
                                },
                            );
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let key = data
                            .get("item_id")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .or_else(|| {
                                data.get("output_index")
                                    .and_then(Value::as_u64)
                                    .map(|i| i.to_string())
                            })
                            .unwrap_or_else(|| "0".to_string());
                        if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                            let entry = pending_calls.entry(key).or_default();
                            entry.arguments_buf.push_str(delta);
                        }
                    }
                    "response.output_item.done" => {
                        if let Some(item) = data.get("item")
                            && item.get("type").and_then(Value::as_str) == Some("function_call")
                        {
                            let key = item
                                .get("id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .or_else(|| {
                                    data.get("output_index")
                                        .and_then(Value::as_u64)
                                        .map(|i| i.to_string())
                                })
                                .unwrap_or_else(|| "0".to_string());

                            let buffered = pending_calls.remove(&key).unwrap_or_default();
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(buffered.call_id);
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(buffered.name);
                            let raw_args = item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(if buffered.arguments_buf.is_empty() {
                                    "{}"
                                } else {
                                    buffered.arguments_buf.as_str()
                                });

                            // #127: same recoverable sentinel as the other drivers, so `Agent` can
                            // ask the model to fix its JSON instead of failing the whole run.
                            let arguments = match serde_json::from_str::<Value>(raw_args) {
                                Ok(arguments) => arguments,
                                Err(e) => json!({
                                    MALFORMED_TOOL_ARGS_KEY: format!("malformed JSON tool arguments: {e}")
                                }),
                            };
                            if tx
                                .send(Ok(ModelStreamChunk::ToolCall(ToolCallRequest {
                                    call_id,
                                    name,
                                    arguments,
                                })))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    "response.completed" | "response.done" => {
                        if let Some(status) =
                            data.pointer("/response/status").and_then(Value::as_str)
                            && !status.is_empty()
                        {
                            let _ = tx
                                .send(Ok(ModelStreamChunk::FinishReason(status.to_string())))
                                .await;
                        }
                        let usage_val = data
                            .get("response")
                            .and_then(|r| r.get("usage"))
                            .or_else(|| data.get("usage"));
                        let usage = parse_responses_usage(usage_val);
                        if tx.send(Ok(ModelStreamChunk::Usage(usage))).await.is_err() {
                            return;
                        }
                        let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
                        emitted_done = true;
                    }
                    "response.incomplete" => {
                        let reason = data
                            .pointer("/response/incomplete_details/reason")
                            .and_then(Value::as_str)
                            .unwrap_or("length");
                        let _ = tx
                            .send(Ok(ModelStreamChunk::FinishReason(reason.to_string())))
                            .await;
                        let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
                        emitted_done = true;
                    }
                    "response.failed" | "error" => {
                        let _ = tx
                            .send(Err(RagoError::provider(
                                ProviderErrorCode::UpstreamUnavailable,
                                "model backend reported a streaming error",
                            )))
                            .await;
                        return;
                    }
                    _ => {}
                }
            }

            if !emitted_done {
                let _ = tx
                    .send(Err(RagoError::provider(
                        ProviderErrorCode::StreamInterrupted,
                        "model backend stream ended before response.completed",
                    )))
                    .await;
            }
        });

        let stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });

        Ok(stream.boxed())
    }
}

/// OpenAI `/v1/embeddings` driver.
pub struct OpenAiEmbeddingModel {
    client: Client,
    config: OpenAiConfig,
    dimensions: Option<usize>,
}

impl OpenAiEmbeddingModel {
    pub fn new(config: OpenAiConfig, dimensions: Option<usize>) -> Result<Self, RagoError> {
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
                        "failed to initialize HTTP client",
                    )
                })?,
        };
        Ok(Self {
            client,
            config,
            dimensions,
        })
    }
}

#[async_trait]
impl EmbeddingModel for OpenAiEmbeddingModel {
    fn provider_id(&self) -> &str {
        "openai"
    }

    fn model_id(&self) -> &str {
        &self.config.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    #[tracing::instrument(skip_all, fields(provider = "openai"))]
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        let url = format!(
            "{}/v1/embeddings",
            self.config.base_url.trim_end_matches('/')
        );
        let mut payload = json!({
            "model": self.config.model_id,
            "input": texts,
        });
        if let (Some(dims), Some(obj)) = (self.dimensions, payload.as_object_mut()) {
            obj.insert("dimensions".to_string(), json!(dims));
        }

        let resp = self
            .client
            .post(url)
            .bearer_auth(&self.config.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| scrub_transport_error(&e))?;

        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Err(scrub_http_status(status));
        }

        let body: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to parse embedding backend response",
            )
        })?;

        let data = body.get("data").and_then(Value::as_array).ok_or_else(|| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "missing data array in embedding response",
            )
        })?;

        let mut embeddings = Vec::with_capacity(data.len());
        for item in data {
            let vec_vals = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RagoError::provider(
                        ProviderErrorCode::InvalidResponse,
                        "missing embedding vector in response item",
                    )
                })?;
            let mut floats = Vec::with_capacity(vec_vals.len());
            for v in vec_vals {
                let f = v.as_f64().ok_or_else(|| {
                    RagoError::provider(
                        ProviderErrorCode::InvalidResponse,
                        "non-numeric value in embedding vector",
                    )
                })?;
                floats.push(f as f32);
            }
            embeddings.push(floats);
        }

        Ok(embeddings)
    }
}
