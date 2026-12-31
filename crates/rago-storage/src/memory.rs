use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::{
    AuditRecord, DataClassification, ErasureReport, MemoryRecord, Message, RagoError,
    RunCheckpoint, RunRecord, SessionOwner, SessionSummary, Storage,
};

/// Backward-compatible alias for `rago_core::MemoryRecord`.
pub type MemoryEntry = MemoryRecord;

#[derive(Debug, Clone)]
struct StoredMessage {
    tenant_id: String,
    subject_id: Option<String>,
    run_id: Option<String>,
    message: Message,
}

#[derive(Debug, Default)]
struct StoreState {
    sessions: HashMap<String, SessionOwner>,
    messages: HashMap<String, Vec<StoredMessage>>,
    runs: HashMap<String, RunRecord>,
    checkpoints: HashMap<String, (Option<String>, RunCheckpoint)>,
    session_vaults: HashMap<(String, String, String), Vec<u8>>,
    memories: Vec<MemoryEntry>,
    audit_logs: Vec<AuditRecord>,
}

impl StoreState {
    fn remove_session(&mut self, tenant_id: &str, session_id: &str) -> bool {
        let mut removed = false;
        if self
            .sessions
            .get(session_id)
            .is_some_and(|owner| owner.tenant_id == tenant_id)
        {
            self.sessions.remove(session_id);
            removed = true;
        }
        if let Some(msgs) = self.messages.get_mut(session_id) {
            let before = msgs.len();
            msgs.retain(|m| m.tenant_id != tenant_id);
            removed |= msgs.len() < before;
            if msgs.is_empty() {
                self.messages.remove(session_id);
            }
        }
        let before = self.runs.len() + self.checkpoints.len() + self.session_vaults.len();
        self.runs
            .retain(|_, r| !(r.tenant_id == tenant_id && r.session_id == session_id));
        self.checkpoints
            .retain(|_, (_, cp)| !(cp.tenant_id == tenant_id && cp.session_id == session_id));
        self.session_vaults
            .retain(|(t, s, _), _| !(t == tenant_id && s == session_id));
        removed |= self.runs.len() + self.checkpoints.len() + self.session_vaults.len() < before;
        removed
    }
}

/// Fast in-memory `Storage` implementation for unit tests and ephemeral runs.
#[derive(Debug, Default)]
pub struct InMemoryStore {
    state: RwLock<StoreState>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append_message_with_subject(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.insert_message(session_id, tenant_id, subject_id, None, msg)
    }

    fn insert_message(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        run_id: Option<&str>,
        msg: &Message,
    ) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard
            .sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionOwner {
                tenant_id: tenant_id.to_string(),
                subject_id: subject_id.map(ToOwned::to_owned),
            });
        guard
            .messages
            .entry(session_id.to_string())
            .or_default()
            .push(StoredMessage {
                tenant_id: tenant_id.to_string(),
                subject_id: subject_id.map(ToOwned::to_owned),
                run_id: run_id.map(ToOwned::to_owned),
                message: msg.clone(),
            });
        Ok(())
    }

    pub fn save_checkpoint_with_subject(
        &self,
        cp: &RunCheckpoint,
        subject_id: Option<&str>,
    ) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let mut stored_cp = cp.clone();
        if stored_cp.subject_id.is_none() {
            stored_cp.subject_id = subject_id.map(ToOwned::to_owned);
        }
        let eff_subject = stored_cp.subject_id.clone();
        guard
            .checkpoints
            .insert(cp.checkpoint_id.clone(), (eff_subject, stored_cp));
        Ok(())
    }

    pub fn delete_checkpoint(&self, checkpoint_id: &str) -> Result<bool, RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard.checkpoints.remove(checkpoint_id).is_some())
    }

    pub fn save_memory(&self, entry: MemoryEntry) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard.memories.push(entry);
        Ok(())
    }

    pub fn list_memories(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<Vec<MemoryEntry>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard
            .memories
            .iter()
            .filter(|m| m.tenant_id == tenant_id && m.subject_id == subject_id)
            .cloned()
            .collect())
    }

    pub fn list_audit_logs(&self) -> Result<Vec<AuditRecord>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard.audit_logs.clone())
    }
}

#[async_trait]
impl Storage for InMemoryStore {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError> {
        self.append_message_with_subject(session_id, "default", None, msg)
    }

    async fn append_message_scoped(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        _data_classification: DataClassification,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.append_message_with_subject(session_id, tenant_id, subject_id, msg)
    }

    async fn append_run_message(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        _data_classification: DataClassification,
        run_id: &str,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.insert_message(session_id, tenant_id, subject_id, Some(run_id), msg)
    }

    async fn list_run_messages(
        &self,
        tenant_id: &str,
        run_id: &str,
    ) -> Result<Vec<Message>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard
            .messages
            .values()
            .flatten()
            .filter(|m| m.tenant_id == tenant_id && m.run_id.as_deref() == Some(run_id))
            .map(|m| m.message.clone())
            .collect())
    }

    async fn list_sessions(
        &self,
        tenant_id: &str,
        subject_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionSummary>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let mut sessions: Vec<SessionSummary> = guard
            .sessions
            .iter()
            .filter(|(_, owner)| {
                owner.tenant_id == tenant_id
                    && subject_id.is_none_or(|sub| owner.subject_id.as_deref() == Some(sub))
            })
            .filter_map(|(session_id, owner)| {
                let messages = guard.messages.get(session_id)?;
                let times = || messages.iter().map(|m| m.message.timestamp);
                Some(SessionSummary {
                    session_id: session_id.clone(),
                    tenant_id: owner.tenant_id.clone(),
                    subject_id: owner.subject_id.clone(),
                    message_count: messages.len() as u64,
                    created_at: times().min()?,
                    last_activity_at: times().max()?,
                })
            })
            .collect();
        sessions.sort_by(|a, b| {
            (b.last_activity_at, &a.session_id).cmp(&(a.last_activity_at, &b.session_id))
        });
        Ok(sessions.into_iter().skip(offset).take(limit).collect())
    }

    async fn delete_session(&self, tenant_id: &str, session_id: &str) -> Result<bool, RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard.remove_session(tenant_id, session_id))
    }

    async fn delete_inactive_sessions(
        &self,
        tenant_id: Option<&str>,
        cutoff: DateTime<Utc>,
    ) -> Result<u64, RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let inactive: Vec<(String, String)> = guard
            .sessions
            .iter()
            .filter(|(session_id, owner)| {
                tenant_id.is_none_or(|t| owner.tenant_id == t)
                    && guard
                        .messages
                        .get(*session_id)
                        .is_none_or(|msgs| msgs.iter().all(|m| m.message.timestamp < cutoff))
                    && guard
                        .runs
                        .values()
                        .filter(|r| &r.session_id == *session_id)
                        .all(|r| r.updated_at < cutoff)
            })
            .map(|(session_id, owner)| (owner.tenant_id.clone(), session_id.clone()))
            .collect();
        for (tenant_id, session_id) in &inactive {
            guard.remove_session(tenant_id, session_id);
        }
        Ok(inactive.len() as u64)
    }

    async fn get_session_owner(&self, session_id: &str) -> Result<Option<SessionOwner>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        if let Some(owner) = guard.sessions.get(session_id) {
            return Ok(Some(owner.clone()));
        }
        Ok(guard
            .messages
            .get(session_id)
            .and_then(|v| v.first())
            .map(|m| SessionOwner {
                tenant_id: m.tenant_id.clone(),
                subject_id: m.subject_id.clone(),
            }))
    }

    async fn list_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let Some(msgs) = guard.messages.get(session_id) else {
            return Ok(Vec::new());
        };
        let skip = msgs.len().saturating_sub(limit);
        Ok(msgs.iter().skip(skip).map(|m| m.message.clone()).collect())
    }

    async fn list_messages_scoped(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let Some(msgs) = guard.messages.get(session_id) else {
            return Ok(Vec::new());
        };
        let filtered: Vec<Message> = msgs
            .iter()
            .filter(|m| {
                m.tenant_id == tenant_id
                    && match subject_id {
                        Some(sub) => m.subject_id.as_deref() == Some(sub),
                        None => m.subject_id.is_none(),
                    }
            })
            .map(|m| m.message.clone())
            .collect();
        let skip = filtered.len().saturating_sub(limit);
        Ok(filtered.into_iter().skip(skip).collect())
    }

    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError> {
        self.save_checkpoint_with_subject(cp, cp.subject_id.as_deref())
    }

    async fn load_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard
            .checkpoints
            .get(checkpoint_id)
            .map(|(_, cp)| cp.clone()))
    }

    async fn take_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard.checkpoints.remove(checkpoint_id).map(|(_, cp)| cp))
    }

    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard.audit_logs.push(event.clone());
        Ok(())
    }

    async fn upsert_run(&self, record: &RunRecord) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard.runs.insert(record.run_id.clone(), record.clone());
        Ok(())
    }

    async fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard.runs.get(run_id).cloned())
    }

    async fn list_runs(
        &self,
        tenant_id: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRecord>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let mut matched: Vec<RunRecord> = guard
            .runs
            .values()
            .filter(|r| {
                r.tenant_id == tenant_id && session_id.is_none_or(|sid| r.session_id == sid)
            })
            .cloned()
            .collect();
        matched.sort_by(|a, b| (b.created_at, &a.run_id).cmp(&(a.created_at, &b.run_id)));
        matched.truncate(limit);
        Ok(matched)
    }

    async fn save_memory(&self, record: &MemoryRecord) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        if let Some(existing) = guard
            .memories
            .iter_mut()
            .find(|m| m.memory_id == record.memory_id)
        {
            *existing = record.clone();
        } else {
            guard.memories.push(record.clone());
        }
        Ok(())
    }

    async fn list_memories(
        &self,
        tenant_id: &str,
        subject_id: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        let matched: Vec<MemoryRecord> = guard
            .memories
            .iter()
            .filter(|m| m.tenant_id == tenant_id && m.subject_id == subject_id)
            .cloned()
            .collect();
        let skip = matched.len().saturating_sub(limit);
        Ok(matched.into_iter().skip(skip).collect())
    }

    async fn erase_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<ErasureReport, RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;

        let mut messages_deleted = 0u64;
        for msgs in guard.messages.values_mut() {
            let before = msgs.len();
            msgs.retain(|m| {
                !(m.tenant_id == tenant_id && m.subject_id.as_deref() == Some(subject_id))
            });
            messages_deleted += (before - msgs.len()) as u64;
        }

        let before_cp = guard.checkpoints.len();
        guard.checkpoints.retain(|_, (subj, cp)| {
            !(cp.tenant_id == tenant_id && subj.as_deref() == Some(subject_id))
        });
        let checkpoints_deleted = (before_cp - guard.checkpoints.len()) as u64;

        let before_mem = guard.memories.len();
        guard
            .memories
            .retain(|m| !(m.tenant_id == tenant_id && m.subject_id == subject_id));
        let memories_deleted = (before_mem - guard.memories.len()) as u64;

        guard.sessions.retain(|_, owner| {
            !(owner.tenant_id == tenant_id && owner.subject_id.as_deref() == Some(subject_id))
        });
        guard.runs.retain(|_, run| {
            !(run.tenant_id == tenant_id && run.subject_id.as_deref() == Some(subject_id))
        });

        guard
            .session_vaults
            .retain(|(t, _, sub), _| !(t == tenant_id && sub == subject_id));

        Ok(ErasureReport {
            tenant_id: tenant_id.to_string(),
            subject_id: subject_id.to_string(),
            messages_deleted,
            checkpoints_deleted,
            memories_deleted,
            vectors_deleted: 0,
        })
    }

    async fn save_session_vault(
        &self,
        tenant_id: &str,
        session_id: &str,
        subject_id: Option<&str>,
        encrypted_blob: &[u8],
    ) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard.session_vaults.insert(
            (
                tenant_id.to_string(),
                session_id.to_string(),
                subject_id.unwrap_or_default().to_string(),
            ),
            encrypted_blob.to_vec(),
        );
        Ok(())
    }

    async fn load_session_vault(
        &self,
        tenant_id: &str,
        session_id: &str,
        subject_id: Option<&str>,
    ) -> Result<Option<Vec<u8>>, RagoError> {
        let guard = self
            .state
            .read()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        Ok(guard
            .session_vaults
            .get(&(
                tenant_id.to_string(),
                session_id.to_string(),
                subject_id.unwrap_or_default().to_string(),
            ))
            .cloned())
    }
}
