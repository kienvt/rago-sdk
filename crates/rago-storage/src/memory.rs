use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use rago_core::{
    AuditRecord, ErasureReport, MemoryRecord, Message, RagoError, RunCheckpoint, Storage,
};

/// Backward-compatible alias for `rago_core::MemoryRecord`.
pub type MemoryEntry = MemoryRecord;

#[derive(Debug, Clone)]
struct StoredMessage {
    tenant_id: String,
    subject_id: Option<String>,
    message: Message,
}

#[derive(Debug, Default)]
struct StoreState {
    messages: HashMap<String, Vec<StoredMessage>>,
    checkpoints: HashMap<String, (Option<String>, RunCheckpoint)>,
    memories: Vec<MemoryEntry>,
    audit_logs: Vec<AuditRecord>,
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
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard
            .messages
            .entry(session_id.to_string())
            .or_default()
            .push(StoredMessage {
                tenant_id: tenant_id.to_string(),
                subject_id: subject_id.map(ToOwned::to_owned),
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
        guard.checkpoints.insert(
            cp.checkpoint_id.clone(),
            (subject_id.map(ToOwned::to_owned), cp.clone()),
        );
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

    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError> {
        self.save_checkpoint_with_subject(cp, None)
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

    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| RagoError::Storage("in-memory store lock poisoned".to_string()))?;
        guard.audit_logs.push(event.clone());
        Ok(())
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

        Ok(ErasureReport {
            tenant_id: tenant_id.to_string(),
            subject_id: subject_id.to_string(),
            messages_deleted,
            checkpoints_deleted,
            memories_deleted,
            vectors_deleted: 0,
        })
    }
}
