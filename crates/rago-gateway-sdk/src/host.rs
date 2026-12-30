use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::StreamExt;
use rago_agent::Agent;
use rago_core::{
    AuditRecord, ContentPart, DataClassification, Member, RagoError, RunCheckpoint, RunContext,
    RunEvent, RunInput, Storage, TaintLevel, TokenUsage,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::coalescer::{DeltaCoalescer, DeltaCoalescerConfig};
use crate::error::GatewayError;
use crate::guard::{GatewayPolicy, IdempotencyCache, RateLimiter};
use crate::plugin::{
    ApprovalPrompt, ChannelTarget, GatewayPlugin, InboundApproval, InboundAttachment, InboundEvent,
    InboundMessage, InboundSink,
};

const MAX_INLINE_ATTACHMENT_CHARS: usize = 32_768;

/// Target Rago runtime hosted behind `GatewayHost`.
#[derive(Clone)]
pub enum GatewayRuntime {
    /// Single `Agent` with full durable HITL `resume_stream_with_feedback` support.
    Agent(Arc<Agent>),
    /// Any composite `Member` (`Team`, `SwarmRunner`, Nested Team).
    Member(Arc<dyn Member>),
}

/// Persisted ownership binding for a pending HITL approval prompt (S17, #50).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalBinding {
    pub conversation_key: String,
    pub tenant_id: String,
    /// User who triggered the run; only this user (or explicit `allowed_approver_user_ids`)
    /// may approve/deny in shared group chats (S17).
    #[serde(default)]
    pub requester_user_id: Option<String>,
}

/// Persisted session metadata per `(channel_id, chat_id[, thread_id])` (#50).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatSessionStats {
    pub session_id: String,
    pub runs: u64,
    pub total_usage: TokenUsage,
}

/// Pluggable state backend for `SessionMapper` enabling restart-safe and multi-instance
/// deployments (#50) as well as atomic approval verification (S17).
#[async_trait]
pub trait GatewayStateStore: Send + Sync {
    async fn get_session(&self, conv_key: &str) -> Result<Option<ChatSessionStats>, GatewayError>;
    async fn upsert_session(
        &self,
        conv_key: &str,
        stats: &ChatSessionStats,
    ) -> Result<(), GatewayError>;
    async fn save_pending_approval(
        &self,
        checkpoint_id: &str,
        binding: &PendingApprovalBinding,
    ) -> Result<(), GatewayError>;
    /// Atomically verifies conversation + approver authorization AND consumes the pending
    /// approval so concurrent double-clicks can never both succeed (S17).
    async fn verify_and_take_approval(
        &self,
        checkpoint_id: &str,
        target: &ChannelTarget,
        allowed_approvers: Option<&HashSet<String>>,
    ) -> Result<PendingApprovalBinding, GatewayError>;
}

fn verify_binding_authorization(
    checkpoint_id: &str,
    binding: &PendingApprovalBinding,
    target: &ChannelTarget,
    allowed_approvers: Option<&HashSet<String>>,
) -> Result<(), GatewayError> {
    if binding.conversation_key != target.conversation_key() {
        return Err(GatewayError::CrossChannelApprovalDenied(
            checkpoint_id.to_string(),
        ));
    }
    // S17: In group chats (or whenever a requester user_id was recorded), prevent arbitrary
    // other participants from approving someone else's privileged tool execution!
    let approver_uid = target.user_id.as_deref();
    if let Some(explicit_approvers) = allowed_approvers {
        if !approver_uid.is_some_and(|uid| explicit_approvers.contains(uid)) {
            return Err(GatewayError::UnauthorizedSender(target.channel_id.clone()));
        }
    } else if let Some(ref requester) = binding.requester_user_id
        && approver_uid != Some(requester.as_str())
    {
        return Err(GatewayError::UnauthorizedSender(target.channel_id.clone()));
    }
    Ok(())
}

/// Default in-memory `GatewayStateStore` using single-lock atomic approval consumption (S17).
#[derive(Default)]
pub struct InMemoryGatewayStateStore {
    sessions: RwLock<HashMap<String, ChatSessionStats>>,
    pending_approvals: RwLock<HashMap<String, PendingApprovalBinding>>,
}

impl InMemoryGatewayStateStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl GatewayStateStore for InMemoryGatewayStateStore {
    async fn get_session(&self, conv_key: &str) -> Result<Option<ChatSessionStats>, GatewayError> {
        Ok(self.sessions.read().await.get(conv_key).cloned())
    }

    async fn upsert_session(
        &self,
        conv_key: &str,
        stats: &ChatSessionStats,
    ) -> Result<(), GatewayError> {
        self.sessions
            .write()
            .await
            .insert(conv_key.to_string(), stats.clone());
        Ok(())
    }

    async fn save_pending_approval(
        &self,
        checkpoint_id: &str,
        binding: &PendingApprovalBinding,
    ) -> Result<(), GatewayError> {
        self.pending_approvals
            .write()
            .await
            .insert(checkpoint_id.to_string(), binding.clone());
        Ok(())
    }

    async fn verify_and_take_approval(
        &self,
        checkpoint_id: &str,
        target: &ChannelTarget,
        allowed_approvers: Option<&HashSet<String>>,
    ) -> Result<PendingApprovalBinding, GatewayError> {
        // S17: Single write lock — verify authorization BEFORE removing, atomically preventing
        // both unauthorized destruction and concurrent double-approval!
        let mut guard = self.pending_approvals.write().await;
        let binding = guard.get(checkpoint_id).cloned().ok_or_else(|| {
            GatewayError::InvalidApproval(format!(
                "no pending approval found for checkpoint '{checkpoint_id}'"
            ))
        })?;
        verify_binding_authorization(checkpoint_id, &binding, target, allowed_approvers)?;
        guard.remove(checkpoint_id);
        Ok(binding)
    }
}

/// Durable `GatewayStateStore` backed by any `rago_core::Storage` (SQLite / PostgreSQL),
/// surviving process restarts and enabling multi-instance gateway deployments (#50).
#[derive(Clone)]
pub struct StorageBackedGatewayStateStore {
    storage: Arc<dyn Storage>,
}

impl StorageBackedGatewayStateStore {
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self { storage }
    }

    fn sess_key(conv_key: &str) -> String {
        format!("gw_sess::{conv_key}")
    }

    fn approval_key(checkpoint_id: &str) -> String {
        format!("gw_ap::{checkpoint_id}")
    }
}

#[async_trait]
impl GatewayStateStore for StorageBackedGatewayStateStore {
    async fn get_session(&self, conv_key: &str) -> Result<Option<ChatSessionStats>, GatewayError> {
        let key = Self::sess_key(conv_key);
        let cp = self
            .storage
            .load_checkpoint(&key)
            .await
            .map_err(GatewayError::Runtime)?;
        match cp {
            Some(c) => {
                let stats: ChatSessionStats = serde_json::from_value(c.state_json)
                    .map_err(|e| GatewayError::Transport(e.to_string()))?;
                Ok(Some(stats))
            }
            None => Ok(None),
        }
    }

    async fn upsert_session(
        &self,
        conv_key: &str,
        stats: &ChatSessionStats,
    ) -> Result<(), GatewayError> {
        let key = Self::sess_key(conv_key);
        let state_json =
            serde_json::to_value(stats).map_err(|e| GatewayError::Transport(e.to_string()))?;
        self.storage
            .save_checkpoint(&RunCheckpoint {
                checkpoint_id: key.clone(),
                run_id: key,
                session_id: stats.session_id.clone(),
                tenant_id: "gateway".to_string(),
                subject_id: None,
                agent_id: "gateway_session_store".to_string(),
                state_json,
                taint: TaintLevel::Trusted,
                data_classification: DataClassification::Level1Public,
                created_at: Utc::now(),
            })
            .await
            .map_err(GatewayError::Runtime)
    }

    async fn save_pending_approval(
        &self,
        checkpoint_id: &str,
        binding: &PendingApprovalBinding,
    ) -> Result<(), GatewayError> {
        let key = Self::approval_key(checkpoint_id);
        let state_json =
            serde_json::to_value(binding).map_err(|e| GatewayError::Transport(e.to_string()))?;
        self.storage
            .save_checkpoint(&RunCheckpoint {
                checkpoint_id: key,
                run_id: checkpoint_id.to_string(),
                session_id: binding.conversation_key.clone(),
                tenant_id: binding.tenant_id.clone(),
                subject_id: binding.requester_user_id.clone(),
                agent_id: "gateway_approval_store".to_string(),
                state_json,
                taint: TaintLevel::Trusted,
                data_classification: DataClassification::Level1Public,
                created_at: Utc::now(),
            })
            .await
            .map_err(GatewayError::Runtime)
    }

    async fn verify_and_take_approval(
        &self,
        checkpoint_id: &str,
        target: &ChannelTarget,
        allowed_approvers: Option<&HashSet<String>>,
    ) -> Result<PendingApprovalBinding, GatewayError> {
        let key = Self::approval_key(checkpoint_id);
        // Peek & authorize first so an unauthorized user cannot destroy a valid pending approval!
        let preview = self
            .storage
            .load_checkpoint(&key)
            .await
            .map_err(GatewayError::Runtime)?
            .ok_or_else(|| {
                GatewayError::InvalidApproval(format!(
                    "no pending approval found for checkpoint '{checkpoint_id}'"
                ))
            })?;
        let preview_binding: PendingApprovalBinding = serde_json::from_value(preview.state_json)
            .map_err(|e| GatewayError::Transport(e.to_string()))?;
        verify_binding_authorization(checkpoint_id, &preview_binding, target, allowed_approvers)?;

        // Atomic DELETE ... RETURNING on SQLite/Postgres guarantees one-time consumption!
        let consumed = self
            .storage
            .take_checkpoint(&key)
            .await
            .map_err(GatewayError::Runtime)?
            .ok_or_else(|| {
                GatewayError::InvalidApproval(format!(
                    "approval for checkpoint '{checkpoint_id}' was already consumed"
                ))
            })?;
        let binding: PendingApprovalBinding = serde_json::from_value(consumed.state_json)
            .map_err(|e| GatewayError::Transport(e.to_string()))?;
        Ok(binding)
    }
}

/// Thread-safe mapper tracking `(channel_id, chat_id) <-> rago_session_id`,
/// active run cancellation tokens (`/stop`), and pending HITL checkpoint ownership.
#[derive(Clone)]
pub struct SessionMapper {
    store: Arc<dyn GatewayStateStore>,
    chat_locks: Arc<RwLock<HashMap<String, Arc<Mutex<()>>>>>,
    active_cancels: Arc<RwLock<HashMap<String, CancellationToken>>>,
}

impl Default for SessionMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionMapper {
    pub fn new() -> Self {
        Self {
            store: Arc::new(InMemoryGatewayStateStore::new()),
            chat_locks: Arc::new(RwLock::new(HashMap::new())),
            active_cancels: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Creates a `SessionMapper` backed by a durable `GatewayStateStore` (#50).
    pub fn with_state_store(store: Arc<dyn GatewayStateStore>) -> Self {
        Self {
            store,
            chat_locks: Arc::new(RwLock::new(HashMap::new())),
            active_cancels: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn get_or_create_session(&self, target: &ChannelTarget) -> String {
        let key = target.conversation_key();
        if let Ok(Some(existing)) = self.store.get_session(&key).await {
            return existing.session_id;
        }
        let stats = ChatSessionStats {
            session_id: format!("gw_{}", Uuid::new_v4()),
            runs: 0,
            total_usage: TokenUsage::default(),
        };
        let _ = self.store.upsert_session(&key, &stats).await;
        stats.session_id
    }

    pub async fn reset_session(&self, target: &ChannelTarget) -> String {
        let key = target.conversation_key();
        let stats = ChatSessionStats {
            session_id: format!("gw_{}", Uuid::new_v4()),
            runs: 0,
            total_usage: TokenUsage::default(),
        };
        let _ = self.store.upsert_session(&key, &stats).await;
        stats.session_id
    }

    pub async fn record_usage(&self, target: &ChannelTarget, usage: TokenUsage) {
        let key = target.conversation_key();
        let mut stats = self
            .store
            .get_session(&key)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| ChatSessionStats {
                session_id: format!("gw_{}", Uuid::new_v4()),
                runs: 0,
                total_usage: TokenUsage::default(),
            });
        stats.runs = stats.runs.saturating_add(1);
        stats.total_usage.add_assign(usage);
        let _ = self.store.upsert_session(&key, &stats).await;
    }

    pub async fn status_summary(&self, target: &ChannelTarget) -> String {
        let key = target.conversation_key();
        match self.store.get_session(&key).await.ok().flatten() {
            Some(st) => format!(
                "Session: {}\nRuns: {}\nTokens: {} (prompt: {}, completion: {})",
                st.session_id,
                st.runs,
                st.total_usage.total_tokens,
                st.total_usage.prompt_tokens,
                st.total_usage.completion_tokens
            ),
            None => "No active session yet. Send any message to start.".to_string(),
        }
    }

    async fn chat_mutex(&self, target: &ChannelTarget) -> Arc<Mutex<()>> {
        let key = target.conversation_key();
        if let Some(lock) = self.chat_locks.read().await.get(&key) {
            return Arc::clone(lock);
        }
        let mut guard = self.chat_locks.write().await;
        Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    async fn set_active_cancel(&self, target: &ChannelTarget, token: CancellationToken) {
        self.active_cancels
            .write()
            .await
            .insert(target.conversation_key(), token);
    }

    async fn clear_active_cancel(&self, target: &ChannelTarget) {
        self.active_cancels
            .write()
            .await
            .remove(&target.conversation_key());
    }

    pub async fn cancel_active_run(&self, target: &ChannelTarget) -> bool {
        if let Some(token) = self
            .active_cancels
            .read()
            .await
            .get(&target.conversation_key())
        {
            token.cancel();
            true
        } else {
            false
        }
    }

    async fn bind_approval(
        &self,
        checkpoint_id: String,
        target: &ChannelTarget,
        tenant_id: String,
    ) -> Result<(), GatewayError> {
        let binding = PendingApprovalBinding {
            conversation_key: target.conversation_key(),
            tenant_id,
            requester_user_id: target.user_id.clone(),
        };
        self.store
            .save_pending_approval(&checkpoint_id, &binding)
            .await
    }

    async fn verify_and_take_approval(
        &self,
        checkpoint_id: &str,
        target: &ChannelTarget,
        allowed_approvers: Option<&HashSet<String>>,
    ) -> Result<PendingApprovalBinding, GatewayError> {
        self.store
            .verify_and_take_approval(checkpoint_id, target, allowed_approvers)
            .await
    }
}

struct RegisteredPlugin {
    plugin: Arc<dyn GatewayPlugin>,
    coalescer: DeltaCoalescerConfig,
}

/// Transport-agnostic multi-channel Gateway Host bridging any number of external `GatewayPlugin`s
/// to a single Rago `Agent` or `Team` runtime with full Guardian + HITL + Rate Limiting + Session Isolation.
#[derive(Clone)]
pub struct GatewayHost {
    runtime: GatewayRuntime,
    plugins: Arc<RwLock<HashMap<String, RegisteredPlugin>>>,
    sessions: SessionMapper,
    policy: GatewayPolicy,
    rate_limiter: Arc<RateLimiter>,
    idempotency: Arc<IdempotencyCache>,
    audit_storage: Option<Arc<dyn Storage>>,
    typing_interval: Duration,
}

impl GatewayHost {
    pub fn new(runtime: GatewayRuntime) -> Self {
        Self {
            runtime,
            plugins: Arc::new(RwLock::new(HashMap::new())),
            sessions: SessionMapper::new(),
            policy: GatewayPolicy::default(),
            rate_limiter: Arc::new(RateLimiter::new()),
            idempotency: Arc::new(IdempotencyCache::new()),
            audit_storage: None,
            typing_interval: Duration::from_secs(4),
        }
    }

    pub fn with_policy(mut self, policy: GatewayPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Configures a durable `GatewayStateStore` (e.g. `StorageBackedGatewayStateStore`)
    /// so sessions and pending approvals survive restarts and scale across instances (#50).
    pub fn with_state_store(mut self, store: Arc<dyn GatewayStateStore>) -> Self {
        self.sessions = SessionMapper::with_state_store(store);
        self
    }

    pub fn with_audit_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.audit_storage = Some(storage);
        self
    }

    pub fn with_typing_interval(mut self, interval: Duration) -> Self {
        self.typing_interval = interval;
        self
    }

    pub fn sessions(&self) -> &SessionMapper {
        &self.sessions
    }

    pub async fn register_plugin(
        &self,
        plugin: Arc<dyn GatewayPlugin>,
        coalescer: DeltaCoalescerConfig,
    ) {
        let id = plugin.channel_id().to_string();
        self.plugins
            .write()
            .await
            .insert(id, RegisteredPlugin { plugin, coalescer });
    }

    async fn get_plugin(&self, channel_id: &str) -> Result<RegisteredPlugin, GatewayError> {
        let guard = self.plugins.read().await;
        let reg = guard
            .get(channel_id)
            .ok_or_else(|| GatewayError::ChannelNotFound(channel_id.to_string()))?;
        Ok(RegisteredPlugin {
            plugin: Arc::clone(&reg.plugin),
            coalescer: reg.coalescer,
        })
    }

    /// Starts all registered `GatewayPlugin` listeners and pumps inbound events concurrently
    /// until `cancel` is triggered.
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), GatewayError> {
        let (tx, mut rx) = mpsc::channel::<InboundEvent>(256);
        let sink = InboundSink::new(tx);

        let snapshot: Vec<Arc<dyn GatewayPlugin>> = self
            .plugins
            .read()
            .await
            .values()
            .map(|r| Arc::clone(&r.plugin))
            .collect();

        for plugin in snapshot {
            let plugin_sink = sink.clone();
            let plugin_cancel = cancel.child_token();
            tokio::spawn(async move {
                tokio::select! {
                    _ = plugin_cancel.cancelled() => {}
                    res = plugin.start(plugin_sink) => {
                        if let Err(err) = res {
                            tracing::warn!(channel = %plugin.channel_id(), error = %err, "gateway plugin exited with error");
                        }
                    }
                }
            });
        }

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                maybe_evt = rx.recv() => {
                    let Some(evt) = maybe_evt else {
                        break;
                    };
                    let host = self.clone();
                    tokio::spawn(async move {
                        if let Err(err) = host.handle_event(evt).await {
                            tracing::warn!(error = %err, "gateway event handling error");
                        }
                    });
                }
            }
        }
        Ok(())
    }

    /// Processes a single inbound event (callable directly from HTTP webhook routes or tests).
    #[tracing::instrument(skip_all)]
    pub async fn handle_event(&self, event: InboundEvent) -> Result<(), GatewayError> {
        match event {
            InboundEvent::Message(msg) => self.handle_message(msg).await,
            InboundEvent::Approval(approval) => self.handle_approval(approval).await,
        }
    }

    async fn handle_message(&self, msg: InboundMessage) -> Result<(), GatewayError> {
        let channel_id = msg.target.channel_id.clone();
        let event_id_opt = msg.event_id.clone();
        // #52: Scope idempotency per `(channel_id, event_id)` and release key if processing fails!
        if let Some(ref event_id) = event_id_opt {
            self.idempotency
                .try_begin(&channel_id, event_id, self.policy.idempotency_ttl)?;
        }

        let res = self.handle_message_inner(msg).await;
        if res.is_err()
            && let Some(ref event_id) = event_id_opt
        {
            self.idempotency.release_on_error(&channel_id, event_id);
        }
        res
    }

    async fn handle_message_inner(&self, msg: InboundMessage) -> Result<(), GatewayError> {
        self.policy.check_sender(&msg.target)?;

        let reg = self.get_plugin(&msg.target.channel_id).await?;
        let trimmed = msg.text.trim();

        // `/stop` executes immediately WITHOUT waiting for the per-chat lock!
        if trimmed.eq_ignore_ascii_case("/stop") || trimmed.eq_ignore_ascii_case("/cancel") {
            let cancelled = self.sessions.cancel_active_run(&msg.target).await;
            let notice = if cancelled {
                "Stopped the active run."
            } else {
                "No active run to stop."
            };
            return reg.plugin.send_notice(&msg.target, notice).await;
        }

        self.rate_limiter
            .check_and_record(&msg.target, self.policy.max_messages_per_minute)?;

        // Per-chat ordering lock: sequential within a chat, concurrent across different chats.
        let lock = self.sessions.chat_mutex(&msg.target).await;
        let _guard = lock.lock().await;

        if trimmed.eq_ignore_ascii_case("/help") {
            return reg
                .plugin
                .send_notice(
                    &msg.target,
                    "Rago Gateway Commands:\n/help — Show commands\n/new — Start a fresh session\n/status — Show session token usage\n/stop — Cancel active run",
                )
                .await;
        }
        if trimmed.eq_ignore_ascii_case("/new") || trimmed.eq_ignore_ascii_case("/clear") {
            let new_sid = self.sessions.reset_session(&msg.target).await;
            return reg
                .plugin
                .send_notice(&msg.target, &format!("Started fresh session: {new_sid}"))
                .await;
        }
        if trimmed.eq_ignore_ascii_case("/status") {
            let summary = self.sessions.status_summary(&msg.target).await;
            return reg.plugin.send_notice(&msg.target, &summary).await;
        }

        let session_id = self.sessions.get_or_create_session(&msg.target).await;
        let cancel = CancellationToken::new();
        self.sessions
            .set_active_cancel(&msg.target, cancel.clone())
            .await;

        let mut ctx = RunContext::new();
        ctx.session_id = session_id;
        ctx.tenant_id = msg.tenant_id.clone();
        ctx.principal = msg.principal.clone();
        ctx.cancel = cancel.clone();

        // #51: Forward real attachment payloads (images -> multimodal ImageUrl, text -> inline content)
        // and elevate taint when untrusted user files are included.
        let (run_input, has_payload) =
            build_run_input_with_attachments(&msg.text, &msg.attachments);
        if has_payload {
            ctx.elevate_taint(TaintLevel::Untrusted);
        }

        let stream_res = match &self.runtime {
            GatewayRuntime::Agent(agent) => agent.run_stream(ctx.clone(), run_input).await,
            GatewayRuntime::Member(member) => member.run_stream(ctx.clone(), run_input).await,
        };

        let result = match stream_res {
            Ok(stream) => {
                self.pump_run_stream(
                    stream,
                    &reg,
                    &msg.target,
                    &ctx.run_id,
                    &ctx.tenant_id,
                    &cancel,
                )
                .await
            }
            Err(err) => Err(GatewayError::Runtime(err)),
        };

        self.sessions.clear_active_cancel(&msg.target).await;
        result
    }

    async fn handle_approval(&self, approval: InboundApproval) -> Result<(), GatewayError> {
        let channel_id = approval.target.channel_id.clone();
        let event_id_opt = approval.event_id.clone();
        if let Some(ref event_id) = event_id_opt {
            self.idempotency
                .try_begin(&channel_id, event_id, self.policy.idempotency_ttl)?;
        }

        let res = self.handle_approval_inner(approval).await;
        if res.is_err()
            && let Some(ref event_id) = event_id_opt
        {
            self.idempotency.release_on_error(&channel_id, event_id);
        }
        res
    }

    async fn handle_approval_inner(&self, approval: InboundApproval) -> Result<(), GatewayError> {
        self.policy.check_sender(&approval.target)?;

        // S17: Atomic verify (conversation + requester/approver) & consume!
        let binding = self
            .sessions
            .verify_and_take_approval(
                &approval.checkpoint_id,
                &approval.target,
                self.policy.allowed_approver_user_ids.as_ref(),
            )
            .await?;

        let reg = self.get_plugin(&approval.target.channel_id).await?;
        let lock = self.sessions.chat_mutex(&approval.target).await;
        let _guard = lock.lock().await;

        if let Some(store) = &self.audit_storage {
            let actor = approval
                .target
                .user_id
                .as_deref()
                .unwrap_or(&approval.target.chat_id);
            let record = AuditRecord::new(
                &binding.tenant_id,
                &approval.checkpoint_id,
                format!("gateway:{}:{}", approval.target.channel_id, actor),
                "gateway_hitl_decision",
                format!("{:?}", approval.decision).to_lowercase(),
            );
            let _ = store.append_audit(&record).await;
        }

        let cancel = CancellationToken::new();
        self.sessions
            .set_active_cancel(&approval.target, cancel.clone())
            .await;

        let mut ctx = RunContext::new();
        ctx.tenant_id = binding.tenant_id.clone();
        ctx.cancel = cancel.clone();

        let stream = match &self.runtime {
            GatewayRuntime::Agent(agent) => agent
                .resume_stream_with_feedback(
                    ctx.clone(),
                    &approval.checkpoint_id,
                    approval.decision,
                    approval.feedback,
                )
                .await
                .map_err(GatewayError::Runtime)?,
            GatewayRuntime::Member(member) => {
                let decision_str = match approval.decision {
                    rago_security::ApprovalDecision::ApproveOnce => "approve_once",
                    rago_security::ApprovalDecision::ApproveSession => "approve_session",
                    rago_security::ApprovalDecision::Deny => "deny",
                };
                member
                    .resume_approval_stream(
                        ctx.clone(),
                        &approval.checkpoint_id,
                        decision_str,
                        approval.feedback,
                    )
                    .await
                    .map_err(GatewayError::Runtime)?
            }
        };

        let result = self
            .pump_run_stream(
                stream,
                &reg,
                &approval.target,
                &ctx.run_id,
                &binding.tenant_id,
                &cancel,
            )
            .await;

        self.sessions.clear_active_cancel(&approval.target).await;
        result
    }

    async fn pump_run_stream(
        &self,
        mut stream: futures::stream::BoxStream<'static, Result<RunEvent, RagoError>>,
        reg: &RegisteredPlugin,
        target: &ChannelTarget,
        run_id: &str,
        tenant_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), GatewayError> {
        let typing_cancel = cancel.child_token();
        let typing_plugin = Arc::clone(&reg.plugin);
        let typing_target = target.clone();
        let typing_every = self.typing_interval;
        let typing_handle = tokio::spawn(async move {
            let _ = typing_plugin.send_typing(&typing_target).await;
            let mut ticker = tokio::time::interval(typing_every);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = typing_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let _ = typing_plugin.send_typing(&typing_target).await;
                    }
                }
            }
        });

        let mut coalescer = DeltaCoalescer::new(run_id, reg.coalescer);
        let mut out_err: Option<GatewayError> = None;

        while let Some(evt_res) = stream.next().await {
            match evt_res {
                Ok(RunEvent::TextDelta { text }) => {
                    if let Some(delta) = coalescer.push(&text) {
                        // #53: Retry transient delta errors and NEVER break/abandon the agent stream
                        // on an intermediate chunk error — always keep pumping toward `send_final`!
                        if let Err(e) =
                            send_delta_with_retry(reg.plugin.as_ref(), target, &delta).await
                        {
                            tracing::warn!(
                                channel = %target.channel_id,
                                error = %e,
                                "transient send_delta failed; continuing stream to deliver final response"
                            );
                        }
                    }
                }
                Ok(RunEvent::ApprovalRequired {
                    checkpoint_id,
                    tool_name,
                    capability,
                    summary,
                    diff_preview,
                }) => {
                    if let Some(delta) = coalescer.flush() {
                        let _ = send_delta_with_retry(reg.plugin.as_ref(), target, &delta).await;
                    }
                    self.sessions
                        .bind_approval(checkpoint_id.clone(), target, tenant_id.to_string())
                        .await?;
                    let prompt = ApprovalPrompt {
                        checkpoint_id,
                        run_id: run_id.to_string(),
                        tool_name,
                        capability,
                        summary,
                        diff_preview,
                    };
                    if let Err(e) = reg.plugin.send_approval_prompt(target, &prompt).await {
                        out_err = Some(e);
                        break;
                    }
                }
                Ok(RunEvent::RunCompleted { output }) => {
                    if let Some(delta) = coalescer.flush() {
                        let _ = send_delta_with_retry(reg.plugin.as_ref(), target, &delta).await;
                    }
                    self.sessions.record_usage(target, output.usage).await;
                    // #53: Always deliver final output with bounded retry!
                    if let Err(e) =
                        send_final_with_retry(reg.plugin.as_ref(), target, &output).await
                    {
                        out_err = Some(e);
                    }
                    break;
                }
                Ok(RunEvent::RunPaused { .. }) => {
                    break;
                }
                Ok(RunEvent::RunFailed { safe_message, .. }) => {
                    let _ = reg
                        .plugin
                        .send_notice(
                            target,
                            &format!("⚠ Request could not be completed: {safe_message}"),
                        )
                        .await;
                }
                Err(err) => {
                    out_err = Some(GatewayError::Runtime(err));
                    break;
                }
                _ => {}
            }
        }

        typing_handle.abort();
        match out_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

async fn send_delta_with_retry(
    plugin: &dyn GatewayPlugin,
    target: &ChannelTarget,
    delta: &crate::plugin::OutboundDelta,
) -> Result<(), GatewayError> {
    let mut last_err = None;
    for attempt in 0..3u32 {
        match plugin.send_delta(target, delta).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(25 * (1u64 << attempt))).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| GatewayError::Transport("send_delta failed".to_string())))
}

async fn send_final_with_retry(
    plugin: &dyn GatewayPlugin,
    target: &ChannelTarget,
    output: &rago_core::RunOutput,
) -> Result<(), GatewayError> {
    let mut last_err = None;
    for attempt in 0..3u32 {
        match plugin.send_final(target, output).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(50 * (1u64 << attempt))).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| GatewayError::Transport("send_final failed".to_string())))
}

fn build_run_input_with_attachments(
    base_text: &str,
    attachments: &[InboundAttachment],
) -> (RunInput, bool) {
    if attachments.is_empty() {
        return (RunInput::new(base_text.to_string()), false);
    }

    let mut prompt = base_text.to_string();
    let mut media_parts: Vec<ContentPart> = Vec::new();
    let mut has_payload = false;

    for att in attachments {
        prompt.push_str(&format!(
            "\n\n[Attachment: {} ({}, {} bytes)]",
            att.filename, att.mime_type, att.size_bytes
        ));
        if let Some(ref txt) = att.text_content {
            has_payload = true;
            let preview: String = txt.chars().take(MAX_INLINE_ATTACHMENT_CHARS).collect();
            prompt.push_str("\n--- BEGIN ATTACHMENT CONTENT ---\n");
            prompt.push_str(&preview);
            prompt.push_str("\n--- END ATTACHMENT CONTENT ---");
        }
        if att.mime_type.to_lowercase().starts_with("image/") {
            if let Some(ref b64) = att.data_base64 {
                has_payload = true;
                media_parts.push(ContentPart::Image {
                    url: None,
                    base64: Some(b64.clone()),
                    mime_type: att.mime_type.clone(),
                });
            } else if let Some(ref url) = att.remote_ref
                && (url.starts_with("http://")
                    || url.starts_with("https://")
                    || url.starts_with("data:"))
            {
                has_payload = true;
                media_parts.push(ContentPart::Image {
                    url: Some(url.clone()),
                    base64: None,
                    mime_type: att.mime_type.clone(),
                });
            }
        } else if let Some(ref b64) = att.data_base64 {
            has_payload = true;
            media_parts.push(ContentPart::File {
                filename: att.filename.clone(),
                mime_type: att.mime_type.clone(),
                base64: Some(b64.clone()),
                url: att.remote_ref.clone(),
            });
        } else if let Some(ref url) = att.remote_ref
            && att.text_content.is_none()
        {
            prompt.push_str(&format!("\nReference: {url}"));
        }
    }

    // #65: Always return a regular `RunInput::new(prompt)` with `.attachments = media_parts`
    // (NEVER `RunInput::from_messages(...)`), so `Agent` still loads prior session history from
    // `Storage` and persists this multimodal user turn cleanly!
    let mut input = RunInput::new(prompt);
    input.attachments = media_parts;
    (input, has_payload)
}
