use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{
    ContentPart, EmbeddingModel, Message, Model, ModelRequest, ModelResponse, ModelStreamChunk,
    ProviderErrorCode, RagoError, Role, TokenUsage, ToolCallRequest, ToolChoice,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::retry::{RetryPolicy, parse_retry_after};
use crate::scrub::{is_retryable_status, scrub_http_response, scrub_transport_error};

/// Configuration for native Google Gemini REST API (`generateContent`, `streamGenerateContent`, `batchEmbedContents`).
/// Passes credentials strictly via the `x-goog-api-key` header (NEVER in URL query strings).
#[derive(Clone)]
pub struct GeminiConfig {
    pub api_key: Zeroizing<String>,
    pub model_id: String,
    pub base_url: String,
    pub thinking_budget: Option<u32>,
    pub retry: RetryPolicy,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub http_client: Option<reqwest::Client>,
}

impl std::fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("thinking_budget", &self.thinking_budget)
            .finish_non_exhaustive()
    }
}

impl GeminiConfig {
    pub fn new(api_key: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            api_key: Zeroizing::new(api_key.into()),
            model_id: model_id.into(),
            base_url: "https://generativelanguage.googleapis.com".to_string(),
            thinking_budget: None,
            retry: RetryPolicy::default(),
            timeout_secs: 120,
            connect_timeout_secs: 15,
            stream_idle_timeout_secs: 60,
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

    pub fn with_thinking_budget(mut self, budget: u32) -> Self {
        self.thinking_budget = Some(budget);
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }
}

/// Native Google Gemini driver (`Model`) supporting multimodal inputs (`inlineData`/`fileData`),
/// native thinking parts (`thought: true`), function calling, structured JSON output, and SSE streaming.
#[derive(Clone)]
pub struct GeminiModel {
    cfg: GeminiConfig,
    client: reqwest::Client,
}

impl GeminiModel {
    pub fn new(cfg: GeminiConfig) -> Result<Self, RagoError> {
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

    fn endpoint(&self, model_id: &str, stream: bool) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        let model_path = if model_id.starts_with("models/") {
            model_id.to_string()
        } else {
            format!("models/{model_id}")
        };
        if stream {
            format!("{base}/v1beta/{model_path}:streamGenerateContent?alt=sse")
        } else {
            format!("{base}/v1beta/{model_path}:generateContent")
        }
    }

    fn build_payload(&self, req: &ModelRequest) -> Value {
        let mut system_parts: Vec<Value> = Vec::new();
        if let Some(ref instr) = req.instructions
            && !instr.trim().is_empty()
        {
            system_parts.push(json!({ "text": instr }));
        }

        // #111: Build `call_id -> tool_name` lookup across conversation history so Gemini
        // `functionResponse.name` always carries the real function name rather than `call_id`!
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for msg in &req.messages {
            for part in &msg.content {
                if let ContentPart::ToolCall(tc) = part {
                    call_id_to_name.insert(tc.call_id.clone(), tc.name.clone());
                }
            }
        }

        let mut contents: Vec<Value> = Vec::new();
        for msg in &req.messages {
            if msg.role == Role::System {
                let t = msg.text_content();
                if !t.trim().is_empty() {
                    system_parts.push(json!({ "text": t }));
                }
                continue;
            }
            if let Some(encoded) = encode_gemini_message(msg, &call_id_to_name) {
                contents.push(encoded);
            }
        }

        let mut gen_cfg = serde_json::Map::new();
        if let Some(temp) = req.temperature {
            gen_cfg.insert("temperature".to_string(), json!(temp));
        }
        if let Some(top_p) = req.top_p {
            gen_cfg.insert("topP".to_string(), json!(top_p));
        }
        if let Some(max_out) = req.max_output_tokens {
            gen_cfg.insert("maxOutputTokens".to_string(), json!(max_out));
        }
        if let Some(budget) = self.cfg.thinking_budget {
            gen_cfg.insert(
                "thinkingConfig".to_string(),
                json!({
                    "thinkingBudget": budget,
                    "includeThoughts": true
                }),
            );
        }
        if let Some(ref spec) = req.structured_output {
            gen_cfg.insert("responseMimeType".to_string(), json!("application/json"));
            gen_cfg.insert("responseSchema".to_string(), spec.schema.clone());
        }

        let mut body = json!({ "contents": contents });
        if let Some(obj) = body.as_object_mut() {
            if !system_parts.is_empty() {
                obj.insert(
                    "systemInstruction".to_string(),
                    json!({ "parts": system_parts }),
                );
            }
            if !gen_cfg.is_empty() {
                obj.insert("generationConfig".to_string(), Value::Object(gen_cfg));
            }
            if !req.tools.is_empty() {
                let decls: Vec<Value> = req
                    .tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters_schema
                        })
                    })
                    .collect();
                obj.insert(
                    "tools".to_string(),
                    json!([{ "functionDeclarations": decls }]),
                );
                if let Some(choice) = &req.tool_choice {
                    let config = match choice {
                        ToolChoice::Auto => json!({ "mode": "AUTO" }),
                        ToolChoice::None => json!({ "mode": "NONE" }),
                        ToolChoice::Required => json!({ "mode": "ANY" }),
                        ToolChoice::Tool { name } => {
                            json!({ "mode": "ANY", "allowedFunctionNames": [name] })
                        }
                    };
                    obj.insert(
                        "toolConfig".to_string(),
                        json!({ "functionCallingConfig": config }),
                    );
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
        url: &str,
        payload: &Value,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, RagoError> {
        for attempt in 0..=self.cfg.retry.max_retries {
            if cancel.is_cancelled() {
                return Err(RagoError::Cancelled);
            }
            // Key passed strictly via header (never in URL query params).
            let send_fut = self
                .client
                .post(url)
                .header("x-goog-api-key", self.cfg.api_key.as_str())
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
            return Err(scrub_http_response("gemini", resp).await);
        }
        Err(RagoError::provider(
            ProviderErrorCode::UpstreamUnavailable,
            "model backend retries exhausted",
        ))
    }
}

#[async_trait]
impl Model for GeminiModel {
    fn provider_id(&self) -> &str {
        "gemini"
    }

    fn model_id(&self) -> &str {
        &self.cfg.model_id
    }

    #[tracing::instrument(skip_all, fields(provider = "gemini", model = %self.cfg.model_id))]
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError> {
        let model_id = if req.model_id.is_empty() {
            &self.cfg.model_id
        } else {
            &req.model_id
        };
        let url = self.endpoint(model_id, false);
        let payload = self.build_payload(&req);
        let cancel = CancellationToken::new();
        let resp = self.send_with_retry(&url, &payload, &cancel).await?;
        let raw: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to decode model response payload",
            )
        })?;
        parse_gemini_response(&raw)
    }

    #[tracing::instrument(skip_all, fields(provider = "gemini", model = %self.cfg.model_id))]
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        let model_id = if req.model_id.is_empty() {
            &self.cfg.model_id
        } else {
            &req.model_id
        };
        let url = self.endpoint(model_id, true);
        let payload = self.build_payload(&req);
        let resp = self.send_with_retry(&url, &payload, &cancel).await?;
        let byte_stream = resp.bytes_stream().eventsource();

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<ModelStreamChunk, RagoError>>(64);
        let idle_timeout = Duration::from_secs(self.cfg.stream_idle_timeout_secs);
        tokio::spawn(async move {
            let mut stream = byte_stream;
            let mut usage = TokenUsage::default();
            let mut saw_finish_reason = false;
            let mut saw_tool_call = false;

            loop {
                let next_item = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(RagoError::Cancelled)).await;
                        return;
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
                        return;
                    }
                };
                let data = ev.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(data) else {
                    continue;
                };

                if let Some(fr) = val
                    .pointer("/candidates/0/finishReason")
                    .and_then(Value::as_str)
                    && !fr.is_empty()
                {
                    saw_finish_reason = true;
                    let _ = tx
                        .send(Ok(ModelStreamChunk::FinishReason(fr.to_string())))
                        .await;
                }

                if let Some(u) = val.get("usageMetadata") {
                    usage.prompt_tokens = u
                        .get("promptTokenCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(usage.prompt_tokens);
                    usage.completion_tokens = u
                        .get("candidatesTokenCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(usage.completion_tokens);
                    usage.total_tokens = u
                        .get("totalTokenCount")
                        .and_then(Value::as_u64)
                        .unwrap_or(usage.prompt_tokens + usage.completion_tokens);
                }

                if let Some(parts) = val
                    .pointer("/candidates/0/content/parts")
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        // #106: Capture Gemini 2.5/3 `thoughtSignature` (present on thought or
                        // functionCall parts) for multi-turn tool-call round-tripping!
                        if let Some(sig) = part
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            && tx
                                .send(Ok(ModelStreamChunk::ThinkingSignature(sig.to_string())))
                                .await
                                .is_err()
                        {
                            return;
                        }
                        let is_thought = part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if let Some(t) = part.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            let chunk = if is_thought {
                                ModelStreamChunk::ThinkingDelta(t.to_string())
                            } else {
                                ModelStreamChunk::TextDelta(t.to_string())
                            };
                            if tx.send(Ok(chunk)).await.is_err() {
                                return;
                            }
                        } else if let Some(fc) = part.get("functionCall") {
                            saw_tool_call = true;
                            let name = fc
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            // #105: Always generate globally unique call_id via UUID v4 so multi-turn
                            // conversations never collide on `gemini_call_1`!
                            let call_id = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .unwrap_or_else(|| {
                                    format!("gemini_call_{}", Uuid::new_v4().simple())
                                });
                            let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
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
                }
            }

            // #104: Detect truncated SSE streams terminating without `finishReason`!
            if !saw_finish_reason && !saw_tool_call {
                let _ = tx
                    .send(Err(RagoError::provider(
                        ProviderErrorCode::StreamInterrupted,
                        "model SSE stream terminated without finishReason",
                    )))
                    .await;
                return;
            }

            let _ = tx.send(Ok(ModelStreamChunk::Usage(usage))).await;
            let _ = tx.send(Ok(ModelStreamChunk::Done)).await;
        });

        let out_stream = futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed();
        Ok(out_stream)
    }
}

/// Native Google Gemini `EmbeddingModel` (`/v1beta/models/{model}:batchEmbedContents`),
/// completely model-agnostic (callers provide whichever embedding model ID & dimensions they choose).
#[derive(Clone)]
pub struct GeminiEmbeddingModel {
    api_key: Zeroizing<String>,
    model_id: String,
    base_url: String,
    dimensions: Option<usize>,
    client: reqwest::Client,
}

impl GeminiEmbeddingModel {
    pub fn new(api_key: impl Into<String>, model_id: impl Into<String>) -> Result<Self, RagoError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| {
                RagoError::provider(
                    ProviderErrorCode::UpstreamUnavailable,
                    "failed initializing embedding HTTP client",
                )
            })?;
        Ok(Self {
            api_key: Zeroizing::new(api_key.into()),
            model_id: model_id.into(),
            base_url: "https://generativelanguage.googleapis.com".to_string(),
            dimensions: None,
            client,
        })
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_dimensions(mut self, dims: usize) -> Self {
        self.dimensions = Some(dims);
        self
    }
}

#[async_trait]
impl EmbeddingModel for GeminiEmbeddingModel {
    fn provider_id(&self) -> &str {
        "gemini"
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    #[tracing::instrument(skip_all, fields(provider = "gemini", model = %self.model_id, count = texts.len()))]
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let model_path = if self.model_id.starts_with("models/") {
            self.model_id.clone()
        } else {
            format!("models/{}", self.model_id)
        };
        let url = format!(
            "{}/v1beta/{}:batchEmbedContents",
            self.base_url.trim_end_matches('/'),
            model_path
        );
        let requests: Vec<Value> = texts
            .iter()
            .map(|text| {
                let mut item = json!({
                    "model": model_path,
                    "content": { "parts": [{ "text": text }] }
                });
                if let Some(dims) = self.dimensions
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("outputDimensionality".to_string(), json!(dims));
                }
                item
            })
            .collect();

        let resp = self
            .client
            .post(&url)
            .header("x-goog-api-key", self.api_key.as_str())
            .json(&json!({ "requests": requests }))
            .send()
            .await
            .map_err(|e| scrub_transport_error(&e))?;

        if !resp.status().is_success() {
            return Err(scrub_http_response("gemini-embed", resp).await);
        }
        let raw: Value = resp.json().await.map_err(|_| {
            RagoError::provider(
                ProviderErrorCode::InvalidResponse,
                "failed to decode embedding response",
            )
        })?;
        let arr = raw
            .get("embeddings")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RagoError::provider(
                    ProviderErrorCode::InvalidResponse,
                    "embedding response missing embeddings array",
                )
            })?;

        let mut out = Vec::with_capacity(arr.len());
        for emb in arr {
            let vals: Vec<f32> = emb
                .get("values")
                .and_then(Value::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(|x| x.as_f64().map(|f| f as f32))
                        .collect()
                })
                .unwrap_or_default();
            out.push(vals);
        }
        Ok(out)
    }
}

fn encode_gemini_message(
    msg: &Message,
    call_id_to_name: &HashMap<String, String>,
) -> Option<Value> {
    let role = match msg.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "model",
        Role::System => return None,
    };

    // #106: Extract any Gemini 2.5/3 `thoughtSignature` recorded on this model turn so we attach
    // it to the first `functionCall` part as required by the Gemini API!
    let turn_thought_sig: Option<String> = msg.content.iter().find_map(|p| match p {
        ContentPart::Thinking {
            signature: Some(sig),
            ..
        } if !sig.is_empty() => Some(sig.clone()),
        _ => None,
    });
    let mut attached_sig_to_call = false;

    let mut parts: Vec<Value> = Vec::new();
    for part in &msg.content {
        match part {
            ContentPart::Text { text } if !text.is_empty() => {
                parts.push(json!({ "text": text }));
            }
            ContentPart::Thinking { text, signature } if !text.is_empty() => {
                let mut obj = json!({ "text": text, "thought": true });
                if let Some(sig) = signature
                    && !sig.is_empty()
                    && let Some(m) = obj.as_object_mut()
                {
                    m.insert("thoughtSignature".to_string(), json!(sig));
                }
                parts.push(obj);
            }
            ContentPart::Image {
                url,
                base64,
                mime_type,
            } => {
                if let Some(b64) = base64 {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": mime_type,
                            "data": b64
                        }
                    }));
                } else if let Some(u) = url {
                    parts.push(json!({
                        "fileData": {
                            "mimeType": mime_type,
                            "fileUri": u
                        }
                    }));
                }
            }
            ContentPart::File {
                mime_type,
                base64,
                url,
                ..
            } => {
                if let Some(b64) = base64 {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": mime_type,
                            "data": b64
                        }
                    }));
                } else if let Some(u) = url {
                    parts.push(json!({
                        "fileData": {
                            "mimeType": mime_type,
                            "fileUri": u
                        }
                    }));
                }
            }
            ContentPart::ToolCall(tc) => {
                let mut fc_part = json!({
                    "functionCall": {
                        "id": tc.call_id,
                        "name": tc.name,
                        "args": tc.arguments
                    }
                });
                if !attached_sig_to_call
                    && let Some(ref sig) = turn_thought_sig
                    && let Some(m) = fc_part.as_object_mut()
                {
                    m.insert("thoughtSignature".to_string(), json!(sig));
                    attached_sig_to_call = true;
                }
                parts.push(fc_part);
            }
            ContentPart::ToolResult {
                call_id,
                output,
                is_error,
            } => {
                // #111: Resolve actual function name from the matching prior ToolCall!
                let fn_name = call_id_to_name
                    .get(call_id)
                    .map(String::as_str)
                    .unwrap_or(call_id.as_str());
                parts.push(json!({
                    "functionResponse": {
                        "id": call_id,
                        "name": fn_name,
                        "response": {
                            "content": output,
                            "is_error": is_error
                        }
                    }
                }));
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        return None;
    }
    Some(json!({
        "role": role,
        "parts": parts
    }))
}

fn parse_gemini_response(raw: &Value) -> Result<ModelResponse, RagoError> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();

    if let Some(parts) = raw
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            let is_thought = part
                .get("thought")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                if is_thought {
                    thinking.push_str(t);
                } else {
                    text.push_str(t);
                }
            } else if let Some(fc) = part.get("functionCall") {
                let name = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("gemini_call_{}", Uuid::new_v4().simple()));
                let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(ToolCallRequest {
                    call_id,
                    name,
                    arguments,
                });
            }
        }
    }

    let prompt_tokens = raw
        .pointer("/usageMetadata/promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = raw
        .pointer("/usageMetadata/candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usage = TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: raw
            .pointer("/usageMetadata/totalTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(prompt_tokens.saturating_add(completion_tokens)),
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
