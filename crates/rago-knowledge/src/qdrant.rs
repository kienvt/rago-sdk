use std::collections::BTreeMap;

use async_trait::async_trait;
use qdrant_client::Qdrant;
use qdrant_client::qdrant::{
    Condition, DeletePointsBuilder, Filter, PointId, PointStruct, PointsIdsList, Range,
    SearchPointsBuilder, UpsertPointsBuilder,
};
use rago_core::{MetadataFilter, RagoError};
use serde_json::Value;
use uuid::Uuid;

use crate::store::{SearchHit, VectorRecord, VectorStore};

/// Compiles a `rago_core::MetadataFilter` into a native Qdrant gRPC Protobuf `Filter`
/// evaluated INSIDE Qdrant's HNSW index prior to similarity scoring (Pre-Filtered RAG).
pub fn compile_qdrant_filter(filter: &MetadataFilter) -> Option<Filter> {
    match filter {
        MetadataFilter::None => None,
        MetadataFilter::Equals { field, value } => Some(Filter::must([Condition::matches(
            field.clone(),
            value.clone(),
        )])),
        MetadataFilter::In { field, values } => {
            if values.is_empty() {
                // Fail-closed: empty IN matches nothing.
                return Some(Filter::must([Condition::matches(
                    "_rago_impossible_acl".to_string(),
                    "__never_match__".to_string(),
                )]));
            }
            Some(Filter::must([Condition::matches(
                field.clone(),
                values.clone(),
            )]))
        }
        MetadataFilter::LteInt { field, value } => Some(Filter::must([Condition::range(
            field.clone(),
            Range {
                lte: Some(*value as f64),
                ..Default::default()
            },
        )])),
        MetadataFilter::And(children) => {
            let conds: Vec<Condition> = children
                .iter()
                .filter_map(|c| compile_qdrant_filter(c).map(Condition::from))
                .collect();
            if conds.is_empty() {
                None
            } else {
                Some(Filter::must(conds))
            }
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                // S14: Fail-closed! An empty `Or([])` (e.g. principal with no groups) MUST match
                // ZERO documents — NEVER degrade to `None` (unfiltered).
                return Some(Filter::must([Condition::matches(
                    "_rago_impossible_acl".to_string(),
                    "__never_match__".to_string(),
                )]));
            }
            let conds: Vec<Condition> = children
                .iter()
                .filter_map(|c| compile_qdrant_filter(c).map(Condition::from))
                .collect();
            if conds.is_empty() {
                None
            } else {
                Some(Filter::should(conds))
            }
        }
    }
}

/// High-throughput Qdrant gRPC `VectorStore` backend built on official `qdrant-client` (port 6334).
pub struct QdrantStore {
    client: Qdrant,
    collection: String,
}

impl QdrantStore {
    pub fn connect(grpc_url: &str, collection: impl Into<String>) -> Result<Self, RagoError> {
        let client = Qdrant::from_url(grpc_url).build().map_err(|e| {
            RagoError::Storage(format!("failed initializing Qdrant gRPC client: {e}"))
        })?;
        Ok(Self {
            client,
            collection: collection.into(),
        })
    }

    pub fn with_api_key(
        grpc_url: &str,
        api_key: impl Into<String>,
        collection: impl Into<String>,
    ) -> Result<Self, RagoError> {
        let client = Qdrant::from_url(grpc_url)
            .api_key(api_key.into())
            .build()
            .map_err(|e| {
                RagoError::Storage(format!("failed initializing Qdrant gRPC client: {e}"))
            })?;
        Ok(Self {
            client,
            collection: collection.into(),
        })
    }
}

fn deterministic_point_uuid(id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, id.as_bytes()).to_string()
}

#[async_trait]
impl VectorStore for QdrantStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        let mut points = Vec::with_capacity(records.len());
        for rec in records {
            let mut payload_map = serde_json::Map::new();
            payload_map.insert("_rago_id".to_string(), Value::String(rec.id.clone()));
            payload_map.insert("_rago_doc_id".to_string(), Value::String(rec.doc_id));
            payload_map.insert("_rago_text".to_string(), Value::String(rec.text));
            for (k, v) in rec.metadata {
                payload_map.insert(k, v);
            }
            let payload = qdrant_client::Payload::try_from(Value::Object(payload_map))
                .map_err(|e| RagoError::Serialization(format!("invalid Qdrant payload: {e}")))?;

            points.push(PointStruct::new(
                deterministic_point_uuid(&rec.id),
                rec.embedding,
                payload,
            ));
        }

        self.client
            .upsert_points(UpsertPointsBuilder::new(&self.collection, points).wait(true))
            .await
            .map_err(|e| RagoError::Storage(format!("Qdrant gRPC upsert failed: {e}")))?;
        Ok(())
    }

    async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        let mut builder =
            SearchPointsBuilder::new(&self.collection, query_embedding.to_vec(), top_k as u64)
                .with_payload(true);
        if let Some(qfilter) = compile_qdrant_filter(filter) {
            builder = builder.filter(qfilter);
        }

        let resp = self
            .client
            .search_points(builder)
            .await
            .map_err(|e| RagoError::Storage(format!("Qdrant gRPC search failed: {e}")))?;

        let mut hits = Vec::with_capacity(resp.result.len());
        for point in resp.result {
            let mut metadata: BTreeMap<String, Value> = BTreeMap::new();
            let mut id = String::new();
            let mut doc_id = String::new();
            let mut text = String::new();

            for (k, val) in point.payload {
                let json_val = serde_json::to_value(&val).unwrap_or(Value::Null);
                match k.as_str() {
                    "_rago_id" => {
                        if let Some(s) = json_val.as_str() {
                            id = s.to_string();
                        }
                    }
                    "_rago_doc_id" => {
                        if let Some(s) = json_val.as_str() {
                            doc_id = s.to_string();
                        }
                    }
                    "_rago_text" => {
                        if let Some(s) = json_val.as_str() {
                            text = s.to_string();
                        }
                    }
                    _ => {
                        metadata.insert(k, json_val);
                    }
                }
            }

            hits.push(SearchHit {
                id,
                doc_id,
                text,
                score: point.score,
                metadata,
            });
        }
        Ok(hits)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let filter = Filter::must([
            Condition::matches("tenant_id".to_string(), tenant_id.to_string()),
            Condition::matches("subject_id".to_string(), subject_id.to_string()),
        ]);
        self.client
            .delete_points(
                DeletePointsBuilder::new(&self.collection)
                    .points(filter)
                    .wait(true),
            )
            .await
            .map_err(|e| RagoError::Storage(format!("Qdrant gRPC erasure failed: {e}")))?;
        Ok(1)
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        let filter = Filter::must([
            Condition::matches("_rago_doc_id".to_string(), doc_id.to_string()),
            Condition::matches("tenant_id".to_string(), tenant_id.to_string()),
        ]);
        self.client
            .delete_points(
                DeletePointsBuilder::new(&self.collection)
                    .points(filter)
                    .wait(true),
            )
            .await
            .map_err(|e| {
                RagoError::Storage(format!("Qdrant delete_by_doc_for_tenant failed: {e}"))
            })?;
        Ok(1)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let filter = Filter::must([Condition::matches(
            "_rago_doc_id".to_string(),
            doc_id.to_string(),
        )]);
        self.client
            .delete_points(
                DeletePointsBuilder::new(&self.collection)
                    .points(filter)
                    .wait(true),
            )
            .await
            .map_err(|e| RagoError::Storage(format!("Qdrant delete_by_doc failed: {e}")))?;
        Ok(1)
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let point_ids: Vec<PointId> = ids
            .iter()
            .map(|id| PointId::from(deterministic_point_uuid(id)))
            .collect();
        let count = point_ids.len() as u64;
        self.client
            .delete_points(
                DeletePointsBuilder::new(&self.collection)
                    .points(PointsIdsList { ids: point_ids })
                    .wait(true),
            )
            .await
            .map_err(|e| RagoError::Storage(format!("Qdrant delete_by_ids failed: {e}")))?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_metadata_filter_into_qdrant_grpc_protobuf_filter() {
        assert!(compile_qdrant_filter(&MetadataFilter::None).is_none());

        let filter = MetadataFilter::And(vec![
            MetadataFilter::Equals {
                field: "tenant_id".to_string(),
                value: "gov-vn".to_string(),
            },
            MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: 2,
            },
            MetadataFilter::Or(vec![
                MetadataFilter::Equals {
                    field: "department".to_string(),
                    value: "legal".to_string(),
                },
                MetadataFilter::In {
                    field: "roles".to_string(),
                    values: vec!["auditor".to_string(), "admin".to_string()],
                },
            ]),
        ]);

        let qf = compile_qdrant_filter(&filter).expect("filter expected");
        assert_eq!(qf.must.len(), 3);
    }
}
