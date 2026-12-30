#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rago_gateway_sdk::{
    ApprovalDecision, ApprovalPrompt, ChannelTarget, GatewayError, GatewayPlugin, InboundApproval,
    InboundAttachment, InboundEvent, InboundMessage, InboundSink, OutboundDelta, RunOutput,
    split_platform_message,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// Zalo OA OpenAPI v3 customer-service text message character limit.
pub const ZALO_OA_MAX_MESSAGE_CHARS: usize = 2_000;

#[derive(Debug, Clone)]
pub struct ZaloOaGatewayConfig {
    pub oa_access_token: String,
    pub app_id: String,
    pub oa_secret_key: String,
    pub api_base_url: String,
    pub tenant_id: String,
    pub max_retries: u32,
}

impl ZaloOaGatewayConfig {
    pub fn new(
        oa_access_token: impl Into<String>,
        app_id: impl Into<String>,
        oa_secret_key: impl Into<String>,
    ) -> Self {
        Self {
            oa_access_token: oa_access_token.into(),
            app_id: app_id.into(),
            oa_secret_key: oa_secret_key.into(),
            api_base_url: "https://openapi.zalo.me".to_string(),
            tenant_id: "default".to_string(),
            max_retries: 2,
        }
    }

    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self
    }
}

/// Computes Zalo OA webhook MAC signature: `mac=hex(sha256(app_id + raw_data + timestamp + oa_secret_key))`.
pub fn compute_zalo_webhook_mac(
    app_id: &str,
    raw_data: &str,
    timestamp: &str,
    oa_secret_key: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(app_id.as_bytes());
    hasher.update(raw_data.as_bytes());
    hasher.update(timestamp.as_bytes());
    hasher.update(oa_secret_key.as_bytes());
    format!("mac={}", hex::encode(hasher.finalize()))
}

/// Constant-time verification of Zalo OA `X-ZEvent-Signature` header.
pub fn verify_zalo_webhook_signature(
    app_id: &str,
    raw_data: &str,
    timestamp: &str,
    oa_secret_key: &str,
    header_signature: &str,
) -> bool {
    let expected = compute_zalo_webhook_mac(app_id, raw_data, timestamp, oa_secret_key);
    constant_time_eq(expected.as_bytes(), header_signature.trim().as_bytes())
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

/// Standalone Zalo OA OpenAPI v3 gateway plugin implementing `rago_gateway_sdk::GatewayPlugin`.
/// Lives strictly outside Rago Core crates.
#[derive(Clone)]
pub struct ZaloOaGatewayPlugin {
    cfg: ZaloOaGatewayConfig,
    client: reqwest::Client,
    webhook_rx: Arc<Mutex<Option<mpsc::Receiver<Value>>>>,
    webhook_tx: mpsc::Sender<Value>,
    cancel: CancellationToken,
}

impl ZaloOaGatewayPlugin {
    pub fn new(cfg: ZaloOaGatewayConfig) -> Result<Self, GatewayError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| GatewayError::Transport(format!("failed to build HTTP client: {e}")))?;
        let (webhook_tx, webhook_rx) = mpsc::channel(256);
        Ok(Self {
            cfg,
            client,
            webhook_rx: Arc::new(Mutex::new(Some(webhook_rx))),
            webhook_tx,
            cancel: CancellationToken::new(),
        })
    }

    pub fn webhook_sender(&self) -> mpsc::Sender<Value> {
        self.webhook_tx.clone()
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
    }

    pub fn verify_signature(&self, raw_data: &str, timestamp: &str, header_sig: &str) -> bool {
        verify_zalo_webhook_signature(
            &self.cfg.app_id,
            raw_data,
            timestamp,
            &self.cfg.oa_secret_key,
            header_sig,
        )
    }

    async fn post_cs_message(&self, body: &Value) -> Result<Value, GatewayError> {
        let url = format!(
            "{}/v3.0/oa/message/cs",
            self.cfg.api_base_url.trim_end_matches('/')
        );
        let mut attempt = 0u32;
        loop {
            let resp = self
                .client
                .post(&url)
                .header("access_token", &self.cfg.oa_access_token)
                .json(body)
                .send()
                .await
                .map_err(|_| {
                    GatewayError::Transport("zalo OA message request failed".to_string())
                })?;
            let status = resp.status();
            let parsed: Value = resp.json().await.unwrap_or_else(|_| json!({"error": -1}));
            let zalo_err = parsed.get("error").and_then(Value::as_i64).unwrap_or(0);

            if status.is_success() && zalo_err == 0 {
                return Ok(parsed);
            }
            if status.as_u16() == 429 && attempt < self.cfg.max_retries {
                tokio::time::sleep(Duration::from_millis(150 * u64::from(attempt + 1))).await;
                attempt += 1;
                continue;
            }
            return Err(GatewayError::Transport(format!(
                "zalo OA API returned HTTP {} (error={zalo_err})",
                status.as_u16()
            )));
        }
    }
}

/// Parses a Zalo OA Webhook JSON event (`user_send_text`, `user_send_file`, HITL button payload
/// or `/approve` `/session` `/deny <cp> [feedback]` commands) into a Rago `InboundEvent`.
pub fn parse_zalo_webhook(payload: &Value, tenant_id: &str) -> Option<InboundEvent> {
    let event_name = payload.get("event_name").and_then(Value::as_str)?;
    let sender_id = payload.pointer("/sender/id").and_then(Value::as_str)?;
    let msg_id = payload
        .pointer("/message/msg_id")
        .and_then(Value::as_str)
        .map(|s| format!("zalo_{s}"));

    let target = ChannelTarget::new("zalo_oa", sender_id).with_user(sender_id);

    if event_name == "user_send_text" {
        let text = payload
            .pointer("/message/text")
            .and_then(Value::as_str)?
            .trim();

        // Parse structured HITL button payload (`hitl:once:<cp>`) or text commands.
        if let Some(approval) = parse_zalo_hitl_text(text, target.clone(), msg_id.clone()) {
            return Some(InboundEvent::Approval(approval));
        }

        let mut inbound = InboundMessage::new(target, text).with_tenant(tenant_id);
        inbound.event_id = msg_id;
        return Some(InboundEvent::Message(inbound));
    }

    if event_name == "user_send_file" {
        let mut attachments = Vec::new();
        if let Some(arr) = payload
            .pointer("/message/attachments")
            .and_then(Value::as_array)
        {
            for att in arr {
                let filename = att
                    .pointer("/payload/name")
                    .and_then(Value::as_str)
                    .unwrap_or("document")
                    .to_string();
                let size_bytes = att
                    .pointer("/payload/size")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| att.pointer("/payload/size").and_then(Value::as_u64))
                    .unwrap_or(0);
                let remote_ref = att
                    .pointer("/payload/url")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                attachments.push(InboundAttachment {
                    filename,
                    mime_type: "application/octet-stream".to_string(),
                    size_bytes,
                    remote_ref,
                    text_content: None,
                    data_base64: None,
                });
            }
        }
        let mut inbound =
            InboundMessage::new(target, "Người dùng đã gửi tệp đính kèm.").with_tenant(tenant_id);
        inbound.event_id = msg_id;
        inbound.attachments = attachments;
        return Some(InboundEvent::Message(inbound));
    }

    None
}

fn parse_zalo_hitl_text(
    text: &str,
    target: ChannelTarget,
    event_id: Option<String>,
) -> Option<InboundApproval> {
    if let Some(rest) = text.strip_prefix("hitl:") {
        let mut parts = rest.splitn(2, ':');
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
        return Some(InboundApproval {
            event_id,
            target,
            checkpoint_id: cp.to_string(),
            decision,
            feedback: None,
        });
    }

    if let Some(cp) = text.strip_prefix("/approve ").map(str::trim)
        && !cp.is_empty()
    {
        return Some(InboundApproval {
            event_id,
            target,
            checkpoint_id: cp.to_string(),
            decision: ApprovalDecision::ApproveOnce,
            feedback: None,
        });
    }
    if let Some(cp) = text.strip_prefix("/session ").map(str::trim)
        && !cp.is_empty()
    {
        return Some(InboundApproval {
            event_id,
            target,
            checkpoint_id: cp.to_string(),
            decision: ApprovalDecision::ApproveSession,
            feedback: None,
        });
    }
    if let Some(rest) = text.strip_prefix("/deny ") {
        let mut parts = rest.trim().splitn(2, char::is_whitespace);
        if let Some(cp) = parts.next().filter(|s| !s.is_empty()) {
            let feedback = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            return Some(InboundApproval {
                event_id,
                target,
                checkpoint_id: cp.to_string(),
                decision: ApprovalDecision::Deny,
                feedback,
            });
        }
    }
    None
}

#[async_trait]
impl GatewayPlugin for ZaloOaGatewayPlugin {
    fn channel_id(&self) -> &str {
        "zalo_oa"
    }

    async fn start(&self, sink: InboundSink) -> Result<(), GatewayError> {
        let maybe_rx = self.webhook_rx.lock().await.take();
        let Some(mut rx) = maybe_rx else {
            return Ok(());
        };
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                maybe_payload = rx.recv() => {
                    let Some(payload) = maybe_payload else {
                        break;
                    };
                    if let Some(event) = parse_zalo_webhook(&payload, &self.cfg.tenant_id)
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
        _target: &ChannelTarget,
        _delta: &OutboundDelta,
    ) -> Result<(), GatewayError> {
        // Zalo OA CS API does not support editing sent messages; buffer deltas and deliver clean chunked final output.
        Ok(())
    }

    async fn send_approval_prompt(
        &self,
        target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError> {
        let summary_text = format!(
            "⚠ Yêu cầu phê duyệt HITL\nCông cụ: {} ({:?})\nNội dung: {}\n\nTrả lời nhanh:\n• /approve {}\n• /session {}\n• /deny {} <lý do>",
            prompt.tool_name,
            prompt.capability,
            prompt.summary,
            prompt.checkpoint_id,
            prompt.checkpoint_id,
            prompt.checkpoint_id
        );
        let safe_text = split_platform_message(&summary_text, ZALO_OA_MAX_MESSAGE_CHARS)
            .into_iter()
            .next()
            .unwrap_or(summary_text);

        let _ = self
            .post_cs_message(&json!({
                "recipient": { "user_id": target.chat_id },
                "message": {
                    "text": safe_text,
                    "attachment": {
                        "type": "template",
                        "payload": {
                            "template_type": "list",
                            "buttons": [
                                {
                                    "title": "✅ Duyệt 1 lần",
                                    "type": "oa.query.show",
                                    "payload": format!("hitl:once:{}", prompt.checkpoint_id)
                                },
                                {
                                    "title": "🔓 Duyệt cả phiên",
                                    "type": "oa.query.show",
                                    "payload": format!("hitl:session:{}", prompt.checkpoint_id)
                                },
                                {
                                    "title": "❌ Từ chối",
                                    "type": "oa.query.show",
                                    "payload": format!("hitl:deny:{}", prompt.checkpoint_id)
                                }
                            ]
                        }
                    }
                }
            }))
            .await?;
        Ok(())
    }

    async fn send_final(
        &self,
        target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError> {
        let chunks = split_platform_message(&output.text, ZALO_OA_MAX_MESSAGE_CHARS);
        for chunk in chunks {
            let _ = self
                .post_cs_message(&json!({
                    "recipient": { "user_id": target.chat_id },
                    "message": { "text": chunk }
                }))
                .await?;
        }
        Ok(())
    }
}
