use std::collections::BTreeMap;

use async_trait::async_trait;
use rago_core::{Principal, RunOutput, ToolCapability};
use rago_security::ApprovalDecision;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::error::GatewayError;

/// Identifies a specific conversation target on an external chat platform.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChannelTarget {
    pub channel_id: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

impl ChannelTarget {
    pub fn new(channel_id: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self {
            channel_id: channel_id.into(),
            chat_id: chat_id.into(),
            thread_id: None,
            user_id: None,
        }
    }

    pub fn with_user(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    pub fn with_thread(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = Some(thread_id.into());
        self
    }

    /// Stable composite key for session isolation and per-chat locking.
    pub fn conversation_key(&self) -> String {
        match &self.thread_id {
            Some(thread) => format!("{}:{}:{}", self.channel_id, self.chat_id, thread),
            None => format!("{}:{}", self.channel_id, self.chat_id),
        }
    }
}

/// Optional file/document attachment metadata and payload carried on an inbound chat message (#51).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundAttachment {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_ref: Option<String>,
    /// Extracted or inline text content (e.g., plain text, markdown, CSV, JSON, OCR text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_content: Option<String>,
    /// Optional base64-encoded binary payload (e.g., inline image/document bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

impl InboundAttachment {
    pub fn new(filename: impl Into<String>, mime_type: impl Into<String>, size_bytes: u64) -> Self {
        Self {
            filename: filename.into(),
            mime_type: mime_type.into(),
            size_bytes,
            remote_ref: None,
            text_content: None,
            data_base64: None,
        }
    }

    pub fn with_remote_ref(mut self, remote_ref: impl Into<String>) -> Self {
        self.remote_ref = Some(remote_ref.into());
        self
    }

    pub fn with_text_content(mut self, text: impl Into<String>) -> Self {
        self.text_content = Some(text.into());
        self
    }

    pub fn with_data_base64(mut self, b64: impl Into<String>) -> Self {
        self.data_base64 = Some(b64.into());
        self
    }
}

/// User message delivered by a `GatewayPlugin` into `GatewayHost`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundMessage {
    /// Optional platform-assigned update/message ID for webhook idempotency deduplication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    pub target: ChannelTarget,
    pub text: String,
    #[serde(default = "default_tenant")]
    pub tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<Principal>,
    #[serde(default)]
    pub attachments: Vec<InboundAttachment>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

fn default_tenant() -> String {
    "default".to_string()
}

impl InboundMessage {
    pub fn new(target: ChannelTarget, text: impl Into<String>) -> Self {
        Self {
            event_id: None,
            target,
            text: text.into(),
            tenant_id: default_tenant(),
            principal: None,
            attachments: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_event_id(mut self, id: impl Into<String>) -> Self {
        self.event_id = Some(id.into());
        self
    }

    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self
    }
}

/// Human-in-the-loop approval callback delivered from a chat platform back to `GatewayHost`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundApproval {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    pub target: ChannelTarget,
    pub checkpoint_id: String,
    pub decision: ApprovalDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// Unified inbound event submitted by any `GatewayPlugin` through `InboundSink`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InboundEvent {
    Message(InboundMessage),
    Approval(InboundApproval),
}

/// Async sender handle passed into `GatewayPlugin::start(sink)`.
#[derive(Clone)]
pub struct InboundSink {
    tx: mpsc::Sender<InboundEvent>,
}

impl InboundSink {
    pub fn new(tx: mpsc::Sender<InboundEvent>) -> Self {
        Self { tx }
    }

    pub async fn send(&self, event: InboundEvent) -> Result<(), GatewayError> {
        self.tx.send(event).await.map_err(|_| GatewayError::Closed)
    }

    pub async fn send_message(&self, msg: InboundMessage) -> Result<(), GatewayError> {
        self.send(InboundEvent::Message(msg)).await
    }

    pub async fn send_approval(&self, approval: InboundApproval) -> Result<(), GatewayError> {
        self.send(InboundEvent::Approval(approval)).await
    }
}

/// Coalesced outbound text delta pushed to a chat platform during streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundDelta {
    pub run_id: String,
    pub text: String,
    pub accumulated_text: String,
    pub sequence: u64,
}

/// Interactive HITL approval prompt rendered by a chat plugin (e.g., Inline Keyboard / OA template).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    pub checkpoint_id: String,
    pub run_id: String,
    pub tool_name: String,
    pub capability: ToolCapability,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

/// Transport-agnostic contract implemented ONLY by external gateway plugins
/// (e.g., `plugins-examples/rago-gateway-telegram`, `plugins-examples/rago-gateway-zalo`).
/// Core SDK crates NEVER import chat platform dependencies.
#[async_trait]
pub trait GatewayPlugin: Send + Sync {
    /// Unique channel identifier (e.g. `"telegram"`, `"zalo_oa"`, `"teams"`, `"eoffice"`).
    fn channel_id(&self) -> &str;

    /// Starts listening for inbound platform events and forwards them via `sink`.
    async fn start(&self, sink: InboundSink) -> Result<(), GatewayError>;

    /// Sends a coalesced streaming text update to `target`.
    async fn send_delta(
        &self,
        target: &ChannelTarget,
        delta: &OutboundDelta,
    ) -> Result<(), GatewayError>;

    /// Sends an interactive HITL approval prompt to `target`.
    async fn send_approval_prompt(
        &self,
        target: &ChannelTarget,
        prompt: &ApprovalPrompt,
    ) -> Result<(), GatewayError>;

    /// Sends the final completed assistant output to `target`.
    async fn send_final(
        &self,
        target: &ChannelTarget,
        output: &RunOutput,
    ) -> Result<(), GatewayError>;

    /// Optional typing indicator heartbeat while the agent/tools are executing (default NoOp).
    async fn send_typing(&self, _target: &ChannelTarget) -> Result<(), GatewayError> {
        Ok(())
    }

    /// Optional system notice delivery (e.g., for `/help`, `/status`, `/new`, `/stop` replies).
    async fn send_notice(&self, target: &ChannelTarget, text: &str) -> Result<(), GatewayError> {
        let output = RunOutput {
            run_id: "notice".to_string(),
            text: text.to_string(),
            usage: Default::default(),
            turns: 0,
            messages: Vec::new(),
            metadata: BTreeMap::new(),
        };
        self.send_final(target, &output).await
    }
}
