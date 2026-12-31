use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use rago_core::{MetadataFilter, ProviderErrorCode, RagoError};
use serde_json::{Value, json};

use crate::chunker::{ChunkKind, DocumentChunk};
use crate::lexical::LexicalIndex;
use crate::store::{SearchHit, VectorRecord, VectorStore, matches_metadata_filter};

/// Validates a metadata key name to prevent query DSL / JSON path injection.
fn validate_field_name(field: &str) -> Result<(), RagoError> {
    if field.is_empty()
        || !field
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(RagoError::InvalidSpec(format!(
            "invalid metadata filter field name '{field}'"
        )));
    }
    Ok(())
}

/// Compiles a `rago_core::MetadataFilter` into an OpenSearch 2.x / Elasticsearch 8.x
/// Query DSL filter object executed BEFORE BM25 or k-NN scoring (true DB-level Pre-Filter).
pub fn compile_opensearch_filter(filter: &MetadataFilter) -> Result<Value, RagoError> {
    match filter {
        MetadataFilter::None => Ok(json!({ "match_all": {} })),
        MetadataFilter::Equals { field, value } => {
            validate_field_name(field)?;
            Ok(json!({
                "term": {
                    format!("metadata.{field}"): value
                }
            }))
        }
        MetadataFilter::In { field, values } => {
            validate_field_name(field)?;
            Ok(json!({
                "terms": {
                    format!("metadata.{field}"): values
                }
            }))
        }
        MetadataFilter::LteInt { field, value } => {
            validate_field_name(field)?;
            Ok(json!({
                "range": {
                    format!("metadata.{field}"): { "lte": value }
                }
            }))
        }
        MetadataFilter::And(children) => {
            if children.is_empty() {
                return Ok(json!({ "match_all": {} }));
            }
            let mut clauses = Vec::with_capacity(children.len());
            for child in children {
                clauses.push(compile_opensearch_filter(child)?);
            }
            Ok(json!({ "bool": { "filter": clauses } }))
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                return Ok(json!({ "bool": { "must_not": [{ "match_all": {} }] } }));
            }
            let mut clauses = Vec::with_capacity(children.len());
            for child in children {
                clauses.push(compile_opensearch_filter(child)?);
            }
            Ok(json!({
                "bool": {
                    "should": clauses,
                    "minimum_should_match": 1
                }
            }))
        }
    }
}

#[derive(Debug, Clone)]
enum OpenSearchAuth {
    None,
    Bearer(String),
    Basic(String),
}

/// Enterprise **OpenSearch 2.x / Elasticsearch 8.x** HTTP JSON backend implementing BOTH
/// [`LexicalIndex`] (BM25 + `bool.filter` pre-filter) and [`VectorStore`] (k-NN + native `knn.<field>.filter`
/// pre-filter), plus Parent Expansion lookup and Right-to-Erasure (`_delete_by_query`).
///
/// Zero heavy native/C++ dependencies — built purely on workspace `reqwest`.
#[derive(Debug, Clone)]
pub struct OpenSearchStore {
    base_url: String,
    index_name: String,
    vector_field: String,
    auth: OpenSearchAuth,
    client: reqwest::Client,
}

impl OpenSearchStore {
    pub fn new(
        base_url: impl Into<String>,
        index_name: impl Into<String>,
    ) -> Result<Self, RagoError> {
        let index = index_name.into();
        validate_field_name(&index)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| RagoError::Internal(format!("failed building OpenSearch client: {e}")))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            index_name: index,
            vector_field: "embedding".to_string(),
            auth: OpenSearchAuth::None,
            client,
        })
    }

    pub fn with_vector_field(mut self, field: impl Into<String>) -> Result<Self, RagoError> {
        let f = field.into();
        validate_field_name(&f)?;
        self.vector_field = f;
        Ok(self)
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.auth = OpenSearchAuth::Bearer(api_key.into());
        self
    }

    pub fn with_basic_auth(mut self, username: &str, password: &str) -> Self {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        self.auth = OpenSearchAuth::Basic(encoded);
        self
    }

    /// Creates the OpenSearch k-NN + BM25 index mapping if it does not already exist.
    pub async fn ensure_index(&self, dimensions: usize) -> Result<(), RagoError> {
        let url = format!("{}/{}", self.base_url, self.index_name);
        let body = json!({
            "settings": {
                "index": {
                    "knn": true
                }
            },
            "mappings": {
                "properties": {
                    "chunk_id": { "type": "keyword" },
                    "doc_id": { "type": "keyword" },
                    "text": { "type": "text" },
                    "is_parent": { "type": "boolean" },
                    "parent_id": { "type": "keyword" },
                    "toc_node_id": { "type": "keyword" },
                    "heading_path": { "type": "text" },
                    "metadata": { "type": "object", "dynamic": true },
                    self.vector_field.clone(): {
                        "type": "knn_vector",
                        "dimension": dimensions,
                        "method": {
                            "name": "hnsw",
                            "space_type": "cosinesimil",
                            "engine": "lucene"
                        }
                    }
                }
            }
        });
        let resp = self
            .apply_auth(self.client.put(&url))
            .json(&body)
            .send()
            .await
            .map_err(|_| {
                RagoError::provider(
                    ProviderErrorCode::UpstreamUnavailable,
                    "opensearch index creation request failed",
                )
            })?;
        // 200/201 created or 400 resource_already_exists_exception are acceptable.
        if resp.status().is_success() || resp.status().as_u16() == 400 {
            Ok(())
        } else {
            Err(RagoError::Storage(format!(
                "opensearch ensure_index returned HTTP {}",
                resp.status().as_u16()
            )))
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            OpenSearchAuth::None => req,
            OpenSearchAuth::Bearer(tok) => req.bearer_auth(tok),
            OpenSearchAuth::Basic(b64) => req.header("Authorization", format!("Basic {b64}")),
        }
    }

    async fn send_ndjson_bulk(&self, lines: &[String]) -> Result<(), RagoError> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut payload = lines.join("\n");
        payload.push('\n');
        let url = format!("{}/_bulk?refresh=true", self.base_url);
        let resp = self
            .apply_auth(self.client.post(&url))
            .header("content-type", "application/x-ndjson")
            .body(payload)
            .send()
            .await
            .map_err(|_| RagoError::Storage("opensearch bulk upsert unreachable".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "opensearch bulk upsert returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        Ok(())
    }

    async fn delete_by_query(&self, query: Value) -> Result<u64, RagoError> {
        let url = format!(
            "{}/{}/_delete_by_query?refresh=true",
            self.base_url, self.index_name
        );
        let resp = self
            .apply_auth(self.client.post(&url))
            .json(&json!({ "query": query }))
            .send()
            .await
            .map_err(|_| {
                RagoError::Storage("opensearch delete_by_query unreachable".to_string())
            })?;
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "opensearch delete_by_query returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|_| RagoError::Storage("invalid opensearch delete response".to_string()))?;
        Ok(body.get("deleted").and_then(Value::as_u64).unwrap_or(0))
    }

    async fn execute_search(
        &self,
        body: Value,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        let url = format!("{}/{}/_search", self.base_url, self.index_name);
        let resp = self
            .apply_auth(self.client.post(&url))
            .json(&body)
            .send()
            .await
            .map_err(|_| RagoError::Storage("opensearch search unreachable".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "opensearch search returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let raw: Value = resp
            .json()
            .await
            .map_err(|_| RagoError::Storage("invalid opensearch search payload".to_string()))?;

        let arr = raw
            .pointer("/hits/hits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut hits = Vec::with_capacity(arr.len());
        for item in arr {
            let source = item.get("_source").cloned().unwrap_or(Value::Null);
            let metadata: BTreeMap<String, Value> = source
                .get("metadata")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            // Defense-in-depth verification of exact MetadataFilter semantics.
            if !matches_metadata_filter(&metadata, filter) {
                continue;
            }
            let id = source
                .get("chunk_id")
                .and_then(Value::as_str)
                .or_else(|| item.get("_id").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let doc_id = source
                .get("doc_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let text = source
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let score = item.get("_score").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            hits.push(SearchHit {
                id,
                doc_id,
                text,
                score,
                metadata,
            });
        }
        Ok(hits)
    }
}

#[async_trait]
impl LexicalIndex for OpenSearchStore {
    async fn upsert_chunks(&self, chunks: Vec<DocumentChunk>) -> Result<(), RagoError> {
        let mut lines = Vec::with_capacity(chunks.len() * 2);
        for chunk in chunks {
            let action = json!({
                "update": {
                    "_index": self.index_name,
                    "_id": chunk.chunk_id
                }
            });
            let doc = json!({
                "doc": {
                    "chunk_id": chunk.chunk_id,
                    "doc_id": chunk.doc_id,
                    "chunk_index": chunk.chunk_index,
                    "section": chunk.section,
                    "parent_id": chunk.parent_id,
                    "toc_node_id": chunk.toc_node_id,
                    "heading_path": chunk.heading_path,
                    "text": chunk.text,
                    "content_hash": chunk.content_hash,
                    "chunk_kind": chunk.chunk_kind,
                    "is_parent": chunk.is_parent,
                    "metadata": chunk.metadata
                },
                "doc_as_upsert": true
            });
            lines.push(serde_json::to_string(&action)?);
            lines.push(serde_json::to_string(&doc)?);
        }
        self.send_ndjson_bulk(&lines).await
    }

    async fn search_lexical(
        &self,
        query: &str,
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        if top_k == 0 || query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let acl_filter = compile_opensearch_filter(filter)?;
        let body = json!({
            "size": top_k,
            "query": {
                "bool": {
                    "must": [
                        { "match": { "text": query } }
                    ],
                    "filter": [
                        { "term": { "is_parent": false } },
                        acl_filter
                    ]
                }
            }
        });
        self.execute_search(body, filter).await
    }

    async fn get_chunk_by_id(&self, chunk_id: &str) -> Result<Option<DocumentChunk>, RagoError> {
        let encoded_id = url_encode_segment(chunk_id);
        let url = format!("{}/{}/_doc/{}", self.base_url, self.index_name, encoded_id);
        let resp = self
            .apply_auth(self.client.get(&url))
            .send()
            .await
            .map_err(|_| RagoError::Storage("opensearch get doc unreachable".to_string()))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "opensearch get doc returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let raw: Value = resp
            .json()
            .await
            .map_err(|_| RagoError::Storage("invalid opensearch doc payload".to_string()))?;
        if !raw.get("found").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        let src = raw.get("_source").cloned().unwrap_or(Value::Null);
        let metadata: BTreeMap<String, Value> = src
            .get("metadata")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let chunk_kind: ChunkKind = src
            .get("chunk_kind")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or(ChunkKind::Text);
        Ok(Some(DocumentChunk {
            chunk_id: src
                .get("chunk_id")
                .and_then(Value::as_str)
                .unwrap_or(chunk_id)
                .to_string(),
            doc_id: src
                .get("doc_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            chunk_index: src.get("chunk_index").and_then(Value::as_u64).unwrap_or(0) as usize,
            section: src.get("section").and_then(Value::as_str).map(String::from),
            text: src
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            metadata,
            parent_id: src
                .get("parent_id")
                .and_then(Value::as_str)
                .map(String::from),
            toc_node_id: src
                .get("toc_node_id")
                .and_then(Value::as_str)
                .map(String::from),
            heading_path: src
                .get("heading_path")
                .and_then(Value::as_str)
                .map(String::from),
            page_range: None,
            byte_range: (0, 0),
            content_hash: src
                .get("content_hash")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            chunk_kind,
            is_parent: src
                .get("is_parent")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }))
    }

    async fn delete_by_ids(&self, chunk_ids: &[String]) -> Result<u64, RagoError> {
        if chunk_ids.is_empty() {
            return Ok(0);
        }
        self.delete_by_query(json!({ "ids": { "values": chunk_ids } }))
            .await
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        self.delete_by_query(json!({ "term": { "doc_id": doc_id } }))
            .await
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        self.delete_by_query(json!({
            "bool": {
                "filter": [
                    { "term": { "metadata.tenant_id": tenant_id } },
                    { "term": { "metadata.subject_id": subject_id } }
                ]
            }
        }))
        .await
    }
}

#[async_trait]
impl VectorStore for OpenSearchStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        let mut lines = Vec::with_capacity(records.len() * 2);
        for rec in records {
            let action = json!({
                "update": {
                    "_index": self.index_name,
                    "_id": rec.id
                }
            });
            let doc = json!({
                "doc": {
                    "chunk_id": rec.id,
                    "doc_id": rec.doc_id,
                    "text": rec.text,
                    "is_parent": false,
                    "metadata": rec.metadata,
                    self.vector_field.clone(): rec.embedding
                },
                "doc_as_upsert": true
            });
            lines.push(serde_json::to_string(&action)?);
            lines.push(serde_json::to_string(&doc)?);
        }
        self.send_ndjson_bulk(&lines).await
    }

    async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        if top_k == 0 || query_embedding.is_empty() {
            return Ok(Vec::new());
        }
        // Native OpenSearch/ES k-NN Pre-Filter evaluated INSIDE the HNSW graph!
        let acl_filter = compile_opensearch_filter(filter)?;
        let body = json!({
            "size": top_k,
            "query": {
                "knn": {
                    self.vector_field.clone(): {
                        "vector": query_embedding,
                        "k": top_k,
                        "filter": acl_filter
                    }
                }
            }
        });
        self.execute_search(body, filter).await
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        LexicalIndex::delete_by_subject(self, tenant_id, subject_id).await
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        LexicalIndex::delete_by_doc(self, doc_id).await
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        self.delete_by_query(json!({
            "bool": {
                "filter": [
                    { "term": { "doc_id": doc_id } },
                    { "term": { "metadata.tenant_id": tenant_id } }
                ]
            }
        }))
        .await
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        LexicalIndex::delete_by_ids(self, ids).await
    }
}

fn url_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
