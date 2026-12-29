use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use async_trait::async_trait;
use rago_core::{MetadataFilter, RagoError};
use serde_json::Value;

use crate::chunker::DocumentChunk;
use crate::store::{SearchHit, matches_metadata_filter};

/// Pluggable lexical (keyword / BM25 / FTS5) search index enforcing **Pre-Filtered RAG**:
/// every backend MUST apply `filter` BEFORE scoring and top-K truncation.
#[async_trait]
pub trait LexicalIndex: Send + Sync {
    async fn upsert_chunks(&self, chunks: Vec<DocumentChunk>) -> Result<(), RagoError>;

    async fn search_lexical(
        &self,
        query: &str,
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError>;

    /// Retrieves a chunk (including `is_parent = true` parent sections) by ID for Parent Expansion.
    async fn get_chunk_by_id(&self, _chunk_id: &str) -> Result<Option<DocumentChunk>, RagoError> {
        Ok(None)
    }

    async fn delete_by_ids(&self, _chunk_ids: &[String]) -> Result<u64, RagoError> {
        Ok(0)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError>;

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError>;
}

/// Vietnamese-aware and legal-code-preserving tokenizer:
/// preserves accented Unicode letters and compound document codes like `134/2025/qh15`, `142/2026/nđ-cp`.
pub fn tokenize_vietnamese_lexical(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in lower.chars() {
        if ch.is_alphanumeric() || ch == '/' || ch == '-' || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            push_clean_tokens(&current, &mut tokens);
            current.clear();
        }
    }
    if !current.is_empty() {
        push_clean_tokens(&current, &mut tokens);
    }
    tokens
}

fn push_clean_tokens(raw: &str, out: &mut Vec<String>) {
    let trimmed = raw.trim_matches(|c: char| !c.is_alphanumeric());
    if trimmed.is_empty() {
        return;
    }
    out.push(trimmed.to_string());
    // Also index sub-parts when a token contains `/` or `-` so querying `"134"` or `"qh15"`
    // still matches `"134/2025/qh15"`, while exact `"134/2025/qh15"` receives an extra IDF boost.
    if trimmed.contains('/') || trimmed.contains('-') {
        for part in trimmed.split(['/', '-']) {
            let clean = part.trim_matches(|c: char| !c.is_alphanumeric());
            if !clean.is_empty() && clean != trimmed {
                out.push(clean.to_string());
            }
        }
    }
}

#[derive(Debug, Clone)]
struct IndexedBm25Doc {
    chunk: DocumentChunk,
    tf: HashMap<String, usize>,
    doc_len: usize,
}

/// Pure-Rust in-memory Okapi BM25 index (`k1 = 1.5`, `b = 0.75`) that strictly applies
/// `MetadataFilter` BEFORE computing IDF/BM25 scores (true Pre-Filtered lexical recall).
#[derive(Debug)]
pub struct InMemoryBm25Index {
    k1: f32,
    b: f32,
    docs: RwLock<BTreeMap<String, IndexedBm25Doc>>,
}

impl Default for InMemoryBm25Index {
    fn default() -> Self {
        Self::new(1.5, 0.75)
    }
}

impl InMemoryBm25Index {
    pub fn new(k1: f32, b: f32) -> Self {
        Self {
            k1,
            b,
            docs: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn len(&self) -> usize {
        self.docs.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get_chunk(&self, chunk_id: &str) -> Option<DocumentChunk> {
        self.docs
            .read()
            .ok()
            .and_then(|g| g.get(chunk_id).map(|d| d.chunk.clone()))
    }
}

#[async_trait]
impl LexicalIndex for InMemoryBm25Index {
    async fn upsert_chunks(&self, chunks: Vec<DocumentChunk>) -> Result<(), RagoError> {
        let mut guard = self
            .docs
            .write()
            .map_err(|_| RagoError::Storage("bm25 index lock poisoned".to_string()))?;
        for chunk in chunks {
            let tokens = tokenize_vietnamese_lexical(&chunk.text);
            let doc_len = tokens.len();
            let mut tf: HashMap<String, usize> = HashMap::new();
            for tok in tokens {
                *tf.entry(tok).or_insert(0) += 1;
            }
            guard.insert(
                chunk.chunk_id.clone(),
                IndexedBm25Doc { chunk, tf, doc_len },
            );
        }
        Ok(())
    }

    async fn search_lexical(
        &self,
        query: &str,
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        if top_k == 0 {
            return Ok(Vec::new());
        }
        let q_tokens = tokenize_vietnamese_lexical(query);
        if q_tokens.is_empty() {
            return Ok(Vec::new());
        }

        let guard = self
            .docs
            .read()
            .map_err(|_| RagoError::Storage("bm25 index lock poisoned".to_string()))?;

        // PRE-FILTER strictly BEFORE BM25 document-frequency & scoring calculations!
        let eligible: Vec<&IndexedBm25Doc> = guard
            .values()
            .filter(|d| !d.chunk.is_parent && matches_metadata_filter(&d.chunk.metadata, filter))
            .collect();

        if eligible.is_empty() {
            return Ok(Vec::new());
        }

        let n = eligible.len() as f32;
        let avg_dl = (eligible.iter().map(|d| d.doc_len).sum::<usize>() as f32 / n).max(1.0);

        let mut unique_q: Vec<&str> = Vec::new();
        for tok in &q_tokens {
            if !unique_q.contains(&tok.as_str()) {
                unique_q.push(tok.as_str());
            }
        }

        let mut df_map: HashMap<&str, usize> = HashMap::new();
        for &qt in &unique_q {
            let df = eligible.iter().filter(|d| d.tf.contains_key(qt)).count();
            df_map.insert(qt, df);
        }

        let mut hits = Vec::new();
        for doc in eligible {
            let mut score = 0.0f32;
            let dl = doc.doc_len as f32;
            for &qt in &unique_q {
                let tf = doc.tf.get(qt).copied().unwrap_or(0) as f32;
                if tf <= 0.0 {
                    continue;
                }
                let df = df_map.get(qt).copied().unwrap_or(0) as f32;
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                let denom = tf + self.k1 * (1.0 - self.b + self.b * (dl / avg_dl));
                score += idf * ((tf * (self.k1 + 1.0)) / denom.max(1e-6));
            }
            if score > 0.0 {
                hits.push(SearchHit {
                    id: doc.chunk.chunk_id.clone(),
                    doc_id: doc.chunk.doc_id.clone(),
                    text: doc.chunk.text.clone(),
                    score,
                    metadata: doc.chunk.metadata.clone(),
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(top_k);
        Ok(hits)
    }

    async fn get_chunk_by_id(&self, chunk_id: &str) -> Result<Option<DocumentChunk>, RagoError> {
        Ok(self.get_chunk(chunk_id))
    }

    async fn delete_by_ids(&self, chunk_ids: &[String]) -> Result<u64, RagoError> {
        let mut guard = self
            .docs
            .write()
            .map_err(|_| RagoError::Storage("bm25 index lock poisoned".to_string()))?;
        let mut removed = 0u64;
        for id in chunk_ids {
            if guard.remove(id).is_some() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .docs
            .write()
            .map_err(|_| RagoError::Storage("bm25 index lock poisoned".to_string()))?;
        let before = guard.len();
        guard.retain(|_, d| d.chunk.doc_id != doc_id);
        Ok((before - guard.len()) as u64)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .docs
            .write()
            .map_err(|_| RagoError::Storage("bm25 index lock poisoned".to_string()))?;
        let before = guard.len();
        guard.retain(|_, d| {
            let t_match = d
                .chunk
                .metadata
                .get("tenant_id")
                .is_some_and(|v| val_eq_str(v, tenant_id));
            let s_match = d
                .chunk
                .metadata
                .get("subject_id")
                .is_some_and(|v| val_eq_str(v, subject_id));
            !(t_match && s_match)
        });
        Ok((before - guard.len()) as u64)
    }
}

fn val_eq_str(v: &Value, expected: &str) -> bool {
    match v {
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        Value::Bool(b) => b.to_string() == expected,
        _ => false,
    }
}

/// Pluggable score fusion strategy combining ranked candidate lists from multiple
/// recall branches (e.g., Lexical BM25/FTS5, Dense Vector, Graph K-Hop).
pub trait ScoreFuser: Send + Sync {
    fn fuse(&self, lists: &[(&str, Vec<SearchHit>)], top_k: usize) -> Vec<SearchHit>;
}

/// Reciprocal Rank Fusion (`RRF`): `score(d) = sum(weight / (k + rank_i(d)))`,
/// scale-invariant across heterogeneous retrieval branches (default `k = 60.0`).
#[derive(Debug, Clone)]
pub struct ReciprocalRankFusion {
    pub k: f32,
    pub weights: BTreeMap<String, f32>,
}

impl Default for ReciprocalRankFusion {
    fn default() -> Self {
        Self {
            k: 60.0,
            weights: BTreeMap::new(),
        }
    }
}

impl ReciprocalRankFusion {
    pub fn new(k: f32) -> Self {
        Self {
            k: k.max(1.0),
            weights: BTreeMap::new(),
        }
    }

    pub fn with_weight(mut self, branch: impl Into<String>, weight: f32) -> Self {
        self.weights.insert(branch.into(), weight.max(0.0));
        self
    }
}

impl ScoreFuser for ReciprocalRankFusion {
    fn fuse(&self, lists: &[(&str, Vec<SearchHit>)], top_k: usize) -> Vec<SearchHit> {
        if top_k == 0 {
            return Vec::new();
        }
        let mut combined: BTreeMap<String, (f32, SearchHit)> = BTreeMap::new();
        for (branch, hits) in lists {
            let weight = self.weights.get(*branch).copied().unwrap_or(1.0);
            for (rank, hit) in hits.iter().enumerate() {
                let contrib = weight / (self.k + (rank as f32) + 1.0);
                combined
                    .entry(hit.id.clone())
                    .and_modify(|(s, _)| *s += contrib)
                    .or_insert_with(|| (contrib, hit.clone()));
            }
        }
        let mut merged: Vec<SearchHit> = combined
            .into_values()
            .map(|(score, mut hit)| {
                hit.score = score;
                hit
            })
            .collect();
        merged.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        merged.truncate(top_k);
        merged
    }
}

/// Min-max normalized linear weighted fusion across recall branches.
#[derive(Debug, Clone, Default)]
pub struct WeightedLinearFusion {
    pub weights: BTreeMap<String, f32>,
}

impl WeightedLinearFusion {
    pub fn with_weight(mut self, branch: impl Into<String>, weight: f32) -> Self {
        self.weights.insert(branch.into(), weight.max(0.0));
        self
    }
}

impl ScoreFuser for WeightedLinearFusion {
    fn fuse(&self, lists: &[(&str, Vec<SearchHit>)], top_k: usize) -> Vec<SearchHit> {
        if top_k == 0 {
            return Vec::new();
        }
        let mut combined: BTreeMap<String, (f32, SearchHit)> = BTreeMap::new();
        for (branch, hits) in lists {
            if hits.is_empty() {
                continue;
            }
            let weight = self.weights.get(*branch).copied().unwrap_or(1.0);
            let max_s = hits
                .iter()
                .map(|h| h.score)
                .fold(f32::NEG_INFINITY, f32::max);
            let min_s = hits.iter().map(|h| h.score).fold(f32::INFINITY, f32::min);
            let range = (max_s - min_s).abs();

            for hit in hits {
                let norm = if range < 1e-6 {
                    1.0
                } else {
                    (hit.score - min_s) / range
                };
                let contrib = weight * norm;
                combined
                    .entry(hit.id.clone())
                    .and_modify(|(s, _)| *s += contrib)
                    .or_insert_with(|| (contrib, hit.clone()));
            }
        }

        let mut merged: Vec<SearchHit> = combined
            .into_values()
            .map(|(score, mut hit)| {
                hit.score = score;
                hit
            })
            .collect();
        merged.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        merged.truncate(top_k);
        merged
    }
}
