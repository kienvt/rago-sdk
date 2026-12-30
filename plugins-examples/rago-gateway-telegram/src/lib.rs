#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rago_gateway_sdk::{
    ApprovalDecision, ApprovalPrompt, ChannelTarget, GatewayError, GatewayPlugin, InboundApproval,
    InboundAttachment, InboundEvent, InboundMessage, InboundSink, OutboundDelta, RunOutput,
    split_platform_message,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

/// Telegram Bot API hard message length limit.
pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4_096;

#[derive(Debug, Clone)]
pub struct TelegramGatewayConfig {
    pub bot_token: String,
    pub api_base_url: String,
    pub webhook_secret_token: Option<String>,
    pub tenant_id: String,
    pub max_retries: u32,
}

impl TelegramGatewayConfig {
    pub fn new(bot_token: impl Into<String>) -> Self {
        Self {
            bot_token: bot_token.into(),
            api_base_url: "https://api.telegram.org".to_string(),
            webhook_secret_token: None,
            tenant_id: "default".to_string(),
            max_retries: 2,
        }
    }

    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    pub fn with_webhook_secret(mut self, secret: impl Into<String>) -> Self {
        self.webhook_secret_token = Some(secret.into());
        self
    }

    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self
    }
}

/// Standalone Telegram Bot API gateway plugin implementing `rago_gateway_sdk::GatewayPlugin`.
/// Lives strictly outside Rago Core crates.
#[derive(Clone)]
pub struct TelegramGatewayPlugin {
    cfg: TelegramGatewayConfig,
    client: reqwest::Client,
    /// Tracks `(chat_id, run_id) -> telegram_message_id` for smooth `editMessageText` streaming.
    stream_messages: Arc<RwLock<HashMap<(String, String), i64>>>,
    webhook_rx: Arc<Mutex<Option<mpsc::Receiver<Value>>>>,
    webhook_tx: mpsc::Sender<Value>,
    cancel: CancellationToken,
}

impl TelegramGatewayPlugin {
    pub fn new(cfg: TelegramGatewayConfig) -> Result<Self, GatewayError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| GatewayError::Transport(format!("failed to build HTTP client: {e}")))?;
        let (webhook_tx, webhook_rx) = mpsc::channel(256);
        Ok(Self {
            cfg,
            client,
            stream_messages: Arc::new(RwLock::new(HashMap::new())),
            webhook_rx: Arc::new(Mutex::new(Some(webhook_rx))),
            webhook_tx,
            cancel: CancellationToken::new(),
        })
    }

    /// Returns a handle to push raw Telegram Webhook JSON updates into this plugin.
    pub fn webhook_sender(&self) -> mpsc::Sender<Value> {
        self.webhook_tx.clone()
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
    }

    /// Constant-time verification of Telegram's `X-Telegram-Bot-Api-Secret-Token` webhook header.
    pub fn verify_secret_token(&self, header_value: Option<&str>) -> bool {
        let Some(expected) = &self.cfg.webhook_secret_token else {
            return true;
        };
        let Some(provided) = header_value else {
            return false;
        };
        constant_time_eq(expected.as_bytes(), provided.as_bytes())
    }

    fn api_url(&self, method: &str) -> String {
        format!(
            "{}/bot{}/{}",
            self.cfg.api_base_url.trim_end_matches('/'),
            self.cfg.bot_token,
            method
        )
    }

    async fn post_api(&self, method: &str, body: &Value) -> Result<Value, GatewayError> {
        let url = self.api_url(method);
        let mut attempt = 0u32;
        loop {
            let resp = self
                .client
                .post(&url)
                .json(body)
                .send()
                .await
                .map_err(|_| {
                    GatewayError::Transport(format!("telegram '{method}' request failed"))
                })?;
            let status = resp.status();
            let parsed: Value = resp.json().await.unwrap_or_else(|_| json!({"ok": false}));

            if status.is_success() && parsed.get("ok").and_then(Value::as_bool).unwrap_or(true) {
                return Ok(parsed);
            }

            if status.as_u16() == 429 && attempt < self.cfg.max_retries {
                let retry_after = parsed
                    .pointer("/parameters/retry_after")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .min(5);
                tokio::time::sleep(Duration::from_millis(retry_after * 100)).await;
                attempt += 1;
                continue;
            }

            return Err(GatewayError::Transport(format!(
                "telegram API '{method}' returned HTTP {}",
                status.as_u16()
            )));
        }
    }

    /// Answers a Telegram inline-keyboard callback query to dismiss the client loading spinner.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: &str,
    ) -> Result<(), GatewayError> {
        let _ = self
            .post_api(
                "answerCallbackQuery",
                &json!({
                    "callback_query_id": callback_query_id,
                    "text": text,
                }),
            )
            .await?;
        Ok(())
    }
}

/// Parses a raw Telegram Bot API `Update` JSON object into a Rago `InboundEvent`.
/// Supports text messages, file attachments, `/deny <cp> <feedback>` commands, and HITL `callback_query` buttons.
pub fn parse_telegram_update(update: &Value, tenant_id: &str) -> Option<InboundEvent> {
    let update_id = update
        .get("update_id")
        .and_then(Value::as_i64)
        .map(|id| format!("tg_upd_{id}"));

    // 1. Inline keyboard HITL callback_query (`hitl:once:<cp>`, `hitl:session:<cp>`, `hitl:deny:<cp>`).
    if let Some(cb) = update.get("callback_query") {
        let data = cb.get("data").and_then(Value::as_str)?;
        let chat_id = cb
            .pointer("/message/chat/id")
            .and_then(Value::as_i64)
            .map(|i| i.to_string())?;
        let user_id = cb
            .pointer("/from/id")
            .and_then(Value::as_i64)
            .map(|i| i.to_string());
        let mut target = ChannelTarget::new("telegram", chat_id);
        if let Some(uid) = user_id {
            target = target.with_user(uid);
        }
        let (decision, checkpoint_id) = parse_hitl_callback_data(data)?;
        return Some(InboundEvent::Approval(InboundApproval {
            event_id: update_id,
            target,
            checkpoint_id,
            decision,
            feedback: None,
        }));
    }

    // 2. Standard message (text, caption, or `/deny <cp> <feedback>`).
    let msg = update.get("message")?;
    let chat_id = msg
        .pointer("/chat/id")
        .and_then(Value::as_i64)
        .map(|i| i.to_string())?;
    let user_id = msg
        .pointer("/from/id")
        .and_then(Value::as_i64)
        .map(|i| i.to_string());
    let mut target = ChannelTarget::new("telegram", chat_id);
    if let Some(uid) = user_id {
        target = target.with_user(uid);
    }

    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();

    // Support text-based `/deny <checkpoint_id> <feedback>` so operators can give guidance on Telegram too!
    if let Some(rest) = text.strip_prefix("/deny ") {
        let mut parts = rest.trim().splitn(2, char::is_whitespace);
        if let Some(cp) = parts.next().filter(|s| !s.is_empty()) {
            let feedback = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            return Some(InboundEvent::Approval(InboundApproval {
                event_id: update_id,
                target,
                checkpoint_id: cp.to_string(),
                decision: ApprovalDecision::Deny,
                feedback,
            }));
        }
    }

    let mut attachments = Vec::new();
    if let Some(doc) = msg.get("document") {
        let filename = doc
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or("attachment")
            .to_string();
        let mime_type = doc
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        let size_bytes = doc.get("file_size").and_then(Value::as_u64).unwrap_or(0);
        let remote_ref = doc
            .get("file_id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        attachments.push(InboundAttachment {
            filename,
            mime_type,
            size_bytes,
            remote_ref,
            text_content: None,
            data_base64: None,
        });
    }

    if text.is_empty() && attachments.is_empty() {
        return None;
    }

    let mut inbound = InboundMessage::new(target, text).with_tenant(tenant_id);
    inbound.event_id = update_id;
    inbound.attachments = attachments;
    Some(InboundEvent::Message(inbound))
}

fn parse_hitl_callback_data(data: &str) -> Option<(ApprovalDecision, String)> {
    let mut parts = data.splitn(3, ':');
    if parts.next()? != "hitl" {
        return None;
    }
    let decision = match parts.next()? {
        "once" => ApprovalDecision::ApproveOnce,
        "session" => ApprovalDecision::ApproveSession,
        "deny" => ApprovalDecision::Deny,
        _ => return None,
    };
    let cp = parts.next()?.trim();
    if cp.is_empty() {
        return None;
    }
    Some((decision, cp.to_string()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[async_trait]
impl GatewayPlugin for TelegramGatewayPlugin {
    fn channel_id(&self) -> &str {
        "telegram"
    }

    async fn start(&self, sink: InboundSink) -> Result<(), GatewayError> {
        let maybe_rx = self.webhook_rx.lock().await.take();
        let Some(mut rx) = maybe_rx else {
            return Ok(());
        };
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                maybe_update = rx.recv() => {
                    let Some(update) = maybe_update else {
                        break;
                    };
                    if let Some(cb_id) = update.pointer("/callback_query/id").and_then(Value::as_str) {
                        let _ = self.answer_callback_query(cb_id, "Decision received").await;
                    }
                    if let Some(event) = parse_telegram_update(&update, &self.cfg.tenant_id)
                        && sink.send(event).await.is_err()
                    {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_delta(
        &self,
        target: &ChannelTarget,
        delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        let key = (target.chat_id.clone(), delta.run_id.clone());
        let existing_msg_id = self.stream_messages.read().await.get(&key).copied();
        let preview = split_platform_message(&delta.accumulated_text, TELEGRAM_MAX_MESSAGE_CHARS)
            .into_iter()
            .next()
            .unwrap_or_default();

        if let Some(msg_id) = existing_msg_id {
            let _ = self
                .post_api(
                    "editMessageText",
                    &json!({
                        "chat_id": target.chat_id,
                        "message_id": msg_id,
                        "text": preview,
                    }),
                )
                .await?;
        } else {
            let resp = self
                .post_api(
                    "sendMessage",
                    &json!({
                        "chat_id": target.chat_id,
                        "text": preview,
                    }),
                )
                .await?;
            if let Some(msg_id) = resp.pointer("/result/message_id").and_then(Value::as_i64) {
                self.stream_messages.write().await.insert(key, msg_id);
            }
        }
        Ok(())
    }

    async fn send_approval_prompt(
        &self,
        target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        let mut text = format!(
            "⚠ Approval Required\nTool: {}\nCapability: {:?}\nSummary: {}",
            prompt.tool_name, prompt.capability, prompt.summary
        );
        if let Some(diff) = &prompt.diff_preview {
            text.push_str("\n\n```diff\n");
            text.push_str(diff);
            text.push_str("\n```");
        }
        text.push_str(&format!(
            "\n\nTip: Reply `/deny {} <reason>` to deny with feedback.",
            prompt.checkpoint_id
        ));

        let truncated = split_platform_message(&text, TELEGRAM_MAX_MESSAGE_CHARS)
            .into_iter()
            .next()
            .unwrap_or(text);

        let _ = self
            .post_api(
                "sendMessage",
                &json!({
                    "chat_id": target.chat_id,
                    "text": truncated,
                    "reply_markup": {
                        "inline_keyboard": [[
                            {
                                "text": "✅ Allow Once",
                                "callback_data": format!("hitl:once:{}", prompt.checkpoint_id)
                            },
                            {
                                "text": "🔓 Allow Session",
                                "callback_data": format!("hitl:session:{}", prompt.checkpoint_id)
                            },
                            {
                                "text": "❌ Deny",
                                "callback_data": format!("hitl:deny:{}", prompt.checkpoint_id)
                            }
                        ]]
                    }
                }),
            )
            .await?;
        Ok(())
    }

    async fn send_final(
        &self,
        target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        let key = (target.chat_id.clone(), output.run_id.clone());
        let existing_msg_id = self.stream_messages.write().await.remove(&key);
        let chunks = split_platform_message(&output.text, TELEGRAM_MAX_MESSAGE_CHARS);

        for (idx, chunk) in chunks.into_iter().enumerate() {
            if idx == 0
                && let Some(msg_id) = existing_msg_id
            {
                let _ = self
                    .post_api(
                        "editMessageText",
                        &json!({
                            "chat_id": target.chat_id,
                            "message_id": msg_id,
                            "text": chunk,
                        }),
                    )
                    .await?;
            } else {
                let _ = self
                    .post_api(
                        "sendMessage",
                        &json!({
                            "chat_id": target.chat_id,
                            "text": chunk,
                        }),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn send_typing(&self, target: &ChannelTarget) -> Result<(), GatewayError> {
        let _ = self
            .post_api(
                "sendChatAction",
                &json!({
                    "chat_id": target.chat_id,
                    "action": "typing",
                }),
            )
            .await;
        Ok(())
    }
}
