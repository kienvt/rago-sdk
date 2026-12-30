use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::GatewayError;
use crate::plugin::ChannelTarget;

/// Access control, per-chat sliding-window rate limiting, and webhook deduplication policy.
#[derive(Debug, Clone)]
pub struct GatewayPolicy {
    pub allowed_chat_ids: Option<HashSet<String>>,
    pub allowed_user_ids: Option<HashSet<String>>,
    /// Optional explicit set of user IDs authorized to approve HITL prompts in shared/group chats (S17).
    pub allowed_approver_user_ids: Option<HashSet<String>>,
    /// Maximum inbound messages allowed per `(channel_id, chat_id)` within 60 seconds (`0` = unlimited).
    pub max_messages_per_minute: u32,
    /// TTL for deduplicating repeated webhook `event_id`s.
    pub idempotency_ttl: Duration,
}

impl Default for GatewayPolicy {
    fn default() -> Self {
        Self {
            allowed_chat_ids: None,
            allowed_user_ids: None,
            allowed_approver_user_ids: None,
            max_messages_per_minute: 30,
            idempotency_ttl: Duration::from_secs(300),
        }
    }
}

impl GatewayPolicy {
    pub fn check_sender(&self, target: &ChannelTarget) -> Result<(), GatewayError> {
        if let Some(allowed_chats) = &self.allowed_chat_ids
            && !allowed_chats.contains(&target.chat_id)
        {
            return Err(GatewayError::UnauthorizedSender(target.channel_id.clone()));
        }
        if let Some(allowed_users) = &self.allowed_user_ids {
            let uid = target.user_id.as_deref().unwrap_or_default();
            if !allowed_users.contains(uid) {
                return Err(GatewayError::UnauthorizedSender(target.channel_id.clone()));
            }
        }
        Ok(())
    }
}

/// Thread-safe sliding-window rate limiter per conversation key.
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_and_record(
        &self,
        target: &ChannelTarget,
        max_per_minute: u32,
    ) -> Result<(), GatewayError> {
        if max_per_minute == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        let key = target.conversation_key();

        let mut map = self
            .windows
            .lock()
            .map_err(|_| GatewayError::Transport("rate limiter lock poisoned".to_string()))?;
        let queue = map.entry(key).or_default();
        while queue.front().is_some_and(|t| *t < cutoff) {
            queue.pop_front();
        }
        if queue.len() >= usize::try_from(max_per_minute).unwrap_or(usize::MAX) {
            return Err(GatewayError::RateLimited {
                channel_id: target.channel_id.clone(),
                chat_id: target.chat_id.clone(),
            });
        }
        queue.push_back(now);
        Ok(())
    }
}

/// Bounded TTL cache preventing duplicate execution when chat platforms retry webhook deliveries.
/// Keys are scoped per `(channel_id, event_id)` and use two-phase `try_begin` / `release_on_error`
/// so two channels sharing an event ID never collide AND transient failures allow safe retries (#52).
#[derive(Default)]
pub struct IdempotencyCache {
    seen: Mutex<HashMap<String, Instant>>,
}

impl IdempotencyCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn scoped_key(channel_id: &str, event_id: &str) -> String {
        format!("{channel_id}:{event_id}")
    }

    /// Backwards-compatible check/mark for single-channel callers.
    pub fn check_and_mark(&self, event_id: &str, ttl: Duration) -> Result<(), GatewayError> {
        self.try_begin("_default", event_id, ttl)
    }

    /// Marks `(channel_id, event_id)` as in-flight; returns `DuplicateEvent` if already in-flight
    /// or completed within `ttl` (#52).
    pub fn try_begin(
        &self,
        channel_id: &str,
        event_id: &str,
        ttl: Duration,
    ) -> Result<(), GatewayError> {
        if event_id.trim().is_empty() || ttl.is_zero() {
            return Ok(());
        }
        let key = Self::scoped_key(channel_id, event_id);
        let now = Instant::now();
        let mut map = self
            .seen
            .lock()
            .map_err(|_| GatewayError::Transport("idempotency cache lock poisoned".to_string()))?;

        if map.len() > 4096 {
            map.retain(|_, ts| now.saturating_duration_since(*ts) < ttl);
        }

        if let Some(prev) = map.get(&key)
            && now.saturating_duration_since(*prev) < ttl
        {
            return Err(GatewayError::DuplicateEvent(event_id.to_string()));
        }
        map.insert(key, now);
        Ok(())
    }

    /// Releases an in-flight event key when handling fails so subsequent webhook retries
    /// are NOT silently dropped (#52).
    pub fn release_on_error(&self, channel_id: &str, event_id: &str) {
        let key = Self::scoped_key(channel_id, event_id);
        if let Ok(mut map) = self.seen.lock() {
            map.remove(&key);
        }
    }
}
