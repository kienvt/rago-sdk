use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::RagoError;
use serde::{Deserialize, Serialize};

use crate::toc::DocumentOutline;

/// Lifecycle status of a knowledge document (critical for legal/policy versioning).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentStatus {
    #[default]
    Active,
    Amended,
    Repealed,
}

/// Content-addressed incremental sync record tracked per document using `blake3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSyncRecord {
    pub doc_id: String,
    pub content_hash: String,
    /// Map of `chunk_id -> blake3(chunk.text)` enabling fine-grained delta re-embedding.
    #[serde(default)]
    pub chunk_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub status: DocumentStatus,
    #[serde(default)]
    pub effective_from: Option<String>,
    #[serde(default)]
    pub effective_to: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Result of comparing incoming document chunks against the `SyncLedger`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDiff {
    pub doc_unchanged: bool,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub unchanged: Vec<String>,
    pub removed: Vec<String>,
}

impl SyncDiff {
    pub fn compute(
        existing: Option<&DocumentSyncRecord>,
        new_doc_hash: &str,
        new_chunk_hashes: &BTreeMap<String, String>,
    ) -> Self {
        let Some(prev) = existing else {
            return Self {
                doc_unchanged: false,
                added: new_chunk_hashes.keys().cloned().collect(),
                modified: Vec::new(),
                unchanged: Vec::new(),
                removed: Vec::new(),
            };
        };

        if prev.content_hash == new_doc_hash && prev.chunk_hashes == *new_chunk_hashes {
            return Self {
                doc_unchanged: true,
                added: Vec::new(),
                modified: Vec::new(),
                unchanged: new_chunk_hashes.keys().cloned().collect(),
                removed: Vec::new(),
            };
        }

        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut unchanged = Vec::new();
        let mut seen = BTreeSet::new();

        for (cid, hash) in new_chunk_hashes {
            seen.insert(cid.as_str());
            match prev.chunk_hashes.get(cid) {
                None => added.push(cid.clone()),
                Some(old_hash) if old_hash == hash => unchanged.push(cid.clone()),
                Some(_) => modified.push(cid.clone()),
            }
        }

        let removed = prev
            .chunk_hashes
            .keys()
            .filter(|cid| !seen.contains(cid.as_str()))
            .cloned()
            .collect();

        Self {
            doc_unchanged: false,
            added,
            modified,
            unchanged,
            removed,
        }
    }
}

/// Optional application-layer cipher hook for encrypting chunk/outline payloads at rest
/// independently of SQLCipher. Defaults to `NoOpContentCipher`.
pub trait ContentCipher: Send + Sync {
    fn encrypt(&self, plaintext: &str) -> Result<String, RagoError>;
    fn decrypt(&self, ciphertext: &str) -> Result<String, RagoError>;
}

/// Pass-through cipher when application-level encryption is not enabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpContentCipher;

impl ContentCipher for NoOpContentCipher {
    fn encrypt(&self, plaintext: &str) -> Result<String, RagoError> {
        Ok(plaintext.to_string())
    }

    fn decrypt(&self, ciphertext: &str) -> Result<String, RagoError> {
        Ok(ciphertext.to_string())
    }
}

/// Storage contract for hierarchical `DocumentOutline` trees and full section lookup
/// powering PageIndex-style Agent tree navigation (`get_document_toc` / `get_document_section`).
#[async_trait]
pub trait TocTreeIndex: Send + Sync {
    async fn upsert_outline(
        &self,
        outline: DocumentOutline,
        full_content: String,
        status: DocumentStatus,
    ) -> Result<(), RagoError>;

    async fn get_outline(&self, doc_id: &str) -> Result<Option<DocumentOutline>, RagoError>;

    async fn find_outline_by_code(
        &self,
        canonical_code: &str,
    ) -> Result<Option<DocumentOutline>, RagoError>;

    async fn get_section_text(
        &self,
        doc_id: &str,
        toc_node_id: &str,
    ) -> Result<Option<String>, RagoError>;

    async fn list_outlines(&self) -> Result<Vec<DocumentOutline>, RagoError>;

    async fn delete_outline(&self, doc_id: &str) -> Result<(), RagoError>;
}

/// Storage contract for `blake3` incremental document sync ledgers.
#[async_trait]
pub trait SyncLedger: Send + Sync {
    async fn get_sync_record(&self, doc_id: &str) -> Result<Option<DocumentSyncRecord>, RagoError>;
    async fn upsert_sync_record(&self, record: DocumentSyncRecord) -> Result<(), RagoError>;
    async fn delete_sync_record(&self, doc_id: &str) -> Result<(), RagoError>;
}

#[derive(Debug, Clone)]
struct StoredOutlineEntry {
    outline: DocumentOutline,
    full_content: String,
    _status: DocumentStatus,
}

/// In-memory implementation of both `TocTreeIndex` and `SyncLedger`.
#[derive(Debug, Default)]
pub struct InMemoryTocSyncStore {
    outlines: RwLock<BTreeMap<String, StoredOutlineEntry>>,
    ledger: RwLock<BTreeMap<String, DocumentSyncRecord>>,
}

impl InMemoryTocSyncStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl TocTreeIndex for InMemoryTocSyncStore {
    async fn upsert_outline(
        &self,
        outline: DocumentOutline,
        full_content: String,
        status: DocumentStatus,
    ) -> Result<(), RagoError> {
        let mut guard = self
            .outlines
            .write()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        guard.insert(
            outline.doc_id.clone(),
            StoredOutlineEntry {
                outline,
                full_content,
                _status: status,
            },
        );
        Ok(())
    }

    async fn get_outline(&self, doc_id: &str) -> Result<Option<DocumentOutline>, RagoError> {
        let guard = self
            .outlines
            .read()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        Ok(guard.get(doc_id).map(|e| e.outline.clone()))
    }

    async fn find_outline_by_code(
        &self,
        canonical_code: &str,
    ) -> Result<Option<DocumentOutline>, RagoError> {
        let guard = self
            .outlines
            .read()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        Ok(guard.values().find_map(|e| {
            e.outline
                .canonical_code
                .as_deref()
                .filter(|c| c.eq_ignore_ascii_case(canonical_code))
                .map(|_| e.outline.clone())
        }))
    }

    async fn get_section_text(
        &self,
        doc_id: &str,
        toc_node_id: &str,
    ) -> Result<Option<String>, RagoError> {
        let guard = self
            .outlines
            .read()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        let Some(entry) = guard.get(doc_id) else {
            return Ok(None);
        };
        let Some(node) = entry.outline.find_node(toc_node_id) else {
            return Ok(None);
        };
        Ok(Some(
            entry
                .outline
                .slice_section_text(&entry.full_content, node)
                .to_string(),
        ))
    }

    async fn list_outlines(&self) -> Result<Vec<DocumentOutline>, RagoError> {
        let guard = self
            .outlines
            .read()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        Ok(guard.values().map(|e| e.outline.clone()).collect())
    }

    async fn delete_outline(&self, doc_id: &str) -> Result<(), RagoError> {
        let mut guard = self
            .outlines
            .write()
            .map_err(|_| RagoError::Storage("toc store lock poisoned".to_string()))?;
        guard.remove(doc_id);
        Ok(())
    }
}

#[async_trait]
impl SyncLedger for InMemoryTocSyncStore {
    async fn get_sync_record(&self, doc_id: &str) -> Result<Option<DocumentSyncRecord>, RagoError> {
        let guard = self
            .ledger
            .read()
            .map_err(|_| RagoError::Storage("sync ledger lock poisoned".to_string()))?;
        Ok(guard.get(doc_id).cloned())
    }

    async fn upsert_sync_record(&self, record: DocumentSyncRecord) -> Result<(), RagoError> {
        let mut guard = self
            .ledger
            .write()
            .map_err(|_| RagoError::Storage("sync ledger lock poisoned".to_string()))?;
        guard.insert(record.doc_id.clone(), record);
        Ok(())
    }

    async fn delete_sync_record(&self, doc_id: &str) -> Result<(), RagoError> {
        let mut guard = self
            .ledger
            .write()
            .map_err(|_| RagoError::Storage("sync ledger lock poisoned".to_string()))?;
        guard.remove(doc_id);
        Ok(())
    }
}
