use std::collections::BTreeMap;
use std::sync::RwLock;

use async_trait::async_trait;
use rago_core::{MetadataFilter, RagoError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorRecord {
    pub id: String,
    pub doc_id: String,
    pub text: String,
    pub embedding: Vec<f32>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    pub doc_id: String,
    pub text: String,
    pub score: f32,
    pub metadata: BTreeMap<String, Value>,
}

/// Pluggable VectorStore contract enforcing **Pre-Filtered RAG**:
/// every backend MUST apply `filter` BEFORE similarity ranking / top-K truncation.
#[async_trait]
pub trait VectorStore: Send + Sync {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError>;

    async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError>;

    /// Right-to-Erasure support: permanently deletes all vectors belonging to `(tenant_id, subject_id)`.
    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError>;

    /// Mandatory document-level deletion for incremental sync updates and `delete_document` (#42).
    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError>;

    /// Like `delete_by_doc`, but only touches records whose `tenant_id` metadata matches, so two
    /// tenants using the same document ID never delete each other's data (S36, #128).
    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError>;

    /// Mandatory chunk-ID batch deletion for delta sync updates (#42).
    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError>;
}

/// Evaluates `MetadataFilter` against a record's metadata map (used for pre-filtering in `InMemoryVectorStore`).
pub fn matches_metadata_filter(
    metadata: &BTreeMap<String, Value>,
    filter: &MetadataFilter,
) -> bool {
    match filter {
        MetadataFilter::None => true,
        MetadataFilter::Equals { field, value } => metadata
            .get(field)
            .is_some_and(|v| value_matches_str(v, value)),
        MetadataFilter::In { field, values } => metadata.get(field).is_some_and(|v| match v {
            Value::Array(arr) => arr
                .iter()
                .any(|item| values.iter().any(|target| value_matches_str(item, target))),
            other => values.iter().any(|target| value_matches_str(other, target)),
        }),
        MetadataFilter::LteInt { field, value } => metadata
            .get(field)
            .and_then(Value::as_i64)
            .is_some_and(|n| n <= *value),
        MetadataFilter::And(filters) => {
            filters.iter().all(|f| matches_metadata_filter(metadata, f))
        }
        MetadataFilter::Or(filters) => filters.iter().any(|f| matches_metadata_filter(metadata, f)),
    }
}

fn value_matches_str(v: &Value, expected: &str) -> bool {
    match v {
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        Value::Bool(b) => b.to_string() == expected,
        _ => false,
    }
}

fn encode_tenant_segment(tenant_id: &str) -> String {
    tenant_id.replace('%', "%25").replace(':', "%3A")
}

/// Injectively scopes a caller-supplied `doc_id` by `tenant_id` (S19, S36) so two tenants ingesting
/// the same `doc_id` never overwrite each other, while preserving clean unprefixed IDs for the
/// single-tenant `"default"` unless escaping a reserved `"t:"` prefix.
pub fn scope_doc_id_for_tenant(tenant_id: &str, raw_doc_id: &str) -> String {
    if tenant_id == "default" && !raw_doc_id.starts_with("t:") {
        raw_doc_id.to_string()
    } else {
        format!("t:{}:{raw_doc_id}", encode_tenant_segment(tenant_id))
    }
}

/// Reverses [`scope_doc_id_for_tenant`]; IDs that are not scoped are returned unchanged.
pub fn unscope_doc_id_for_tenant(tenant_id: &str, stored_doc_id: &str) -> String {
    let prefix = format!("t:{}:", encode_tenant_segment(tenant_id));
    stored_doc_id
        .strip_prefix(&prefix)
        .unwrap_or(stored_doc_id)
        .to_string()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 { 0.0 } else { dot / denom }
}

/// Thread-safe in-memory `VectorStore` applying `MetadataFilter` BEFORE cosine similarity scoring.
#[derive(Debug, Default)]
pub struct InMemoryVectorStore {
    records: RwLock<BTreeMap<String, VectorRecord>>,
}

impl InMemoryVectorStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.records.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl VectorStore for InMemoryVectorStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        let mut guard = self
            .records
            .write()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;
        for rec in records {
            guard.insert(rec.id.clone(), rec);
        }
        Ok(())
    }

    async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        if top_k == 0 {
            return Ok(Vec::new());
        }
        let guard = self
            .records
            .read()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;

        // PRE-FILTER strictly BEFORE similarity scoring and top-K selection!
        let mut scored: Vec<SearchHit> = guard
            .values()
            .filter(|rec| matches_metadata_filter(&rec.metadata, filter))
            .map(|rec| SearchHit {
                id: rec.id.clone(),
                doc_id: rec.doc_id.clone(),
                text: rec.text.clone(),
                score: cosine_similarity(query_embedding, &rec.embedding),
                metadata: rec.metadata.clone(),
            })
            .collect();

        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(top_k);
        Ok(scored)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .records
            .write()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;
        let before = guard.len();
        guard.retain(|_, rec| {
            let t_match = rec
                .metadata
                .get("tenant_id")
                .is_some_and(|v| value_matches_str(v, tenant_id));
            let s_match = rec
                .metadata
                .get("subject_id")
                .is_some_and(|v| value_matches_str(v, subject_id));
            !(t_match && s_match)
        });
        Ok((before - guard.len()) as u64)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .records
            .write()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;
        let before = guard.len();
        guard.retain(|_, rec| rec.doc_id != doc_id);
        Ok((before - guard.len()) as u64)
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        let mut guard = self
            .records
            .write()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;
        let before = guard.len();
        guard.retain(|_, rec| {
            rec.doc_id != doc_id
                || !rec
                    .metadata
                    .get("tenant_id")
                    .is_some_and(|v| value_matches_str(v, tenant_id))
        });
        Ok((before - guard.len()) as u64)
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        let mut guard = self
            .records
            .write()
            .map_err(|_| RagoError::Storage("vector store lock poisoned".to_string()))?;
        let mut removed = 0u64;
        for id in ids {
            if guard.remove(id).is_some() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}
