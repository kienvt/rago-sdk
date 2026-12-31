use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{MetadataFilter, RagoError};
use serde_json::{Value, json};

use crate::store::{SearchHit, VectorRecord, VectorStore, matches_metadata_filter};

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

fn escape_milvus_str(val: &str) -> String {
    val.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Compiles a `rago_core::MetadataFilter` into a Milvus 2.4+ boolean expression
/// evaluated INSIDE Milvus's vector index BEFORE ANN similarity ranking (Pre-Filtered RAG).
pub fn compile_milvus_filter(filter: &MetadataFilter) -> Result<String, RagoError> {
    match filter {
        MetadataFilter::None => Ok(String::new()),
        MetadataFilter::Equals { field, value } => {
            validate_field_name(field)?;
            Ok(format!(
                "(metadata[\"{field}\"] == \"{}\")",
                escape_milvus_str(value)
            ))
        }
        MetadataFilter::In { field, values } => {
            validate_field_name(field)?;
            if values.is_empty() {
                return Ok("(1 == 0)".to_string());
            }
            let list = values
                .iter()
                .map(|v| format!("\"{}\"", escape_milvus_str(v)))
                .collect::<Vec<_>>()
                .join(", ");
            Ok(format!(
                "(metadata[\"{field}\"] in [{list}] or json_contains_any(metadata[\"{field}\"], [{list}]))"
            ))
        }
        MetadataFilter::LteInt { field, value } => {
            validate_field_name(field)?;
            Ok(format!("(metadata[\"{field}\"] <= {value})"))
        }
        MetadataFilter::And(children) => {
            let mut parts = Vec::new();
            for child in children {
                let expr = compile_milvus_filter(child)?;
                if !expr.is_empty() {
                    parts.push(expr);
                }
            }
            if parts.is_empty() {
                Ok(String::new())
            } else {
                Ok(format!("({})", parts.join(" and ")))
            }
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                return Ok("(1 == 0)".to_string());
            }
            let mut parts = Vec::new();
            for child in children {
                let expr = compile_milvus_filter(child)?;
                if !expr.is_empty() {
                    parts.push(expr);
                }
            }
            if parts.is_empty() {
                Ok(String::new())
            } else {
                Ok(format!("({})", parts.join(" or ")))
            }
        }
    }
}

/// Enterprise **Milvus 2.4+ / Zilliz Cloud** `VectorStore` backend built on the official
/// **Milvus RESTful API v2** (`/v2/vectordb/entities/{upsert,search,delete}`).
///
/// Enforces true DB-level Pre-Filtered RAG via `compile_milvus_filter`, supports Right-to-Erasure,
/// and adds ZERO native/C++ or protobuf build overhead.
#[derive(Debug, Clone)]
pub struct MilvusStore {
    base_url: String,
    collection_name: String,
    db_name: Option<String>,
    anns_field: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl MilvusStore {
    pub fn new(
        base_url: impl Into<String>,
        collection_name: impl Into<String>,
    ) -> Result<Self, RagoError> {
        let collection = collection_name.into();
        validate_field_name(&collection)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| RagoError::Internal(format!("failed building Milvus client: {e}")))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            collection_name: collection,
            db_name: None,
            anns_field: "vector".to_string(),
            token: None,
            client,
        })
    }

    pub fn with_db_name(mut self, db_name: impl Into<String>) -> Self {
        self.db_name = Some(db_name.into());
        self
    }

    pub fn with_anns_field(mut self, field: impl Into<String>) -> Result<Self, RagoError> {
        let f = field.into();
        validate_field_name(&f)?;
        self.anns_field = f;
        Ok(self)
    }

    /// Sets the Bearer token (`user:password` for self-hosted Milvus or API key for Zilliz Cloud).
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    async fn post_v2(&self, path: &str, mut body: Value) -> Result<Value, RagoError> {
        if let Some(ref db) = self.db_name
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("dbName".to_string(), Value::String(db.clone()));
        }
        let url = format!("{}{path}", self.base_url);
        let mut req = self.client.post(&url).json(&body);
        if let Some(ref tok) = self.token {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| RagoError::Storage("milvus endpoint unreachable".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "milvus returned HTTP status {}",
                resp.status().as_u16()
            )));
        }
        let parsed: Value = resp
            .json()
            .await
            .map_err(|_| RagoError::Storage("milvus returned malformed JSON".to_string()))?;
        // Milvus REST v2 uses `code == 0` (or `200`) for success; never leak raw upstream error message.
        if let Some(code) = parsed.get("code").and_then(Value::as_i64)
            && code != 0
            && code != 200
        {
            return Err(RagoError::Storage(format!(
                "milvus operation rejected with code {code}"
            )));
        }
        Ok(parsed)
    }
}

#[async_trait]
impl VectorStore for MilvusStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        if records.is_empty() {
            return Ok(());
        }
        let data: Vec<Value> = records
            .into_iter()
            .map(|rec| {
                json!({
                    "id": rec.id,
                    "doc_id": rec.doc_id,
                    "text": rec.text,
                    self.anns_field.clone(): rec.embedding,
                    "metadata": rec.metadata
                })
            })
            .collect();
        let body = json!({
            "collectionName": self.collection_name,
            "data": data
        });
        let _ = self.post_v2("/v2/vectordb/entities/upsert", body).await?;
        Ok(())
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
        let filter_expr = compile_milvus_filter(filter)?;
        let mut body = json!({
            "collectionName": self.collection_name,
            "annsField": self.anns_field,
            "data": [query_embedding],
            "limit": top_k,
            "outputFields": ["id", "doc_id", "text", "metadata"]
        });
        if !filter_expr.is_empty()
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("filter".to_string(), Value::String(filter_expr));
        }

        let resp = self.post_v2("/v2/vectordb/entities/search", body).await?;
        let items = resp
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut hits = Vec::with_capacity(items.len());
        for item in items {
            let metadata: BTreeMap<String, Value> = item
                .get("metadata")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            if !matches_metadata_filter(&metadata, filter) {
                continue;
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let doc_id = item
                .get("doc_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let score = item
                .get("distance")
                .or_else(|| item.get("score"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32;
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

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let filter = format!(
            "metadata[\"tenant_id\"] == \"{}\" and metadata[\"subject_id\"] == \"{}\"",
            escape_milvus_str(tenant_id),
            escape_milvus_str(subject_id)
        );
        let resp = self
            .post_v2(
                "/v2/vectordb/entities/delete",
                json!({
                    "collectionName": self.collection_name,
                    "filter": filter
                }),
            )
            .await?;
        Ok(resp
            .pointer("/data/deleteCount")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        let filter = format!(
            "doc_id == \"{}\" and metadata[\"tenant_id\"] == \"{}\"",
            escape_milvus_str(doc_id),
            escape_milvus_str(tenant_id)
        );
        let resp = self
            .post_v2(
                "/v2/vectordb/entities/delete",
                json!({
                    "collectionName": self.collection_name,
                    "filter": filter
                }),
            )
            .await?;
        Ok(resp
            .pointer("/data/deleteCount")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let filter = format!("doc_id == \"{}\"", escape_milvus_str(doc_id));
        let resp = self
            .post_v2(
                "/v2/vectordb/entities/delete",
                json!({
                    "collectionName": self.collection_name,
                    "filter": filter
                }),
            )
            .await?;
        Ok(resp
            .pointer("/data/deleteCount")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let list = ids
            .iter()
            .map(|id| format!("\"{}\"", escape_milvus_str(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let resp = self
            .post_v2(
                "/v2/vectordb/entities/delete",
                json!({
                    "collectionName": self.collection_name,
                    "filter": format!("id in [{list}]")
                }),
            )
            .await?;
        Ok(resp
            .pointer("/data/deleteCount")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }
}
