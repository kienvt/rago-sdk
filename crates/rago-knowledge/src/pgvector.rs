use std::collections::BTreeMap;

use async_trait::async_trait;
use rago_core::{MetadataFilter, RagoError};
use sqlx::{AssertSqlSafe, PgPool, Row};

use crate::store::{SearchHit, VectorRecord, VectorStore};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgBindValue {
    Text(String),
    TextArray(Vec<String>),
    Int(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPgFilter {
    pub sql_clause: String,
    pub bindings: Vec<PgBindValue>,
}

/// Validates a JSONB metadata key to prevent SQL injection.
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

/// Compiles a `MetadataFilter` into a strictly parameterized PostgreSQL JSONB `WHERE` clause
/// executed BEFORE pgvector `<=>` distance ranking (true DB-level pre-filtering).
pub fn compile_pg_filter(
    filter: &MetadataFilter,
    start_param_idx: usize,
) -> Result<CompiledPgFilter, RagoError> {
    let mut bindings = Vec::new();
    let mut next_idx = start_param_idx.max(1);
    let sql_clause = compile_node(filter, &mut bindings, &mut next_idx)?;
    Ok(CompiledPgFilter {
        sql_clause,
        bindings,
    })
}

fn compile_node(
    filter: &MetadataFilter,
    bindings: &mut Vec<PgBindValue>,
    next_idx: &mut usize,
) -> Result<String, RagoError> {
    match filter {
        MetadataFilter::None => Ok("TRUE".to_string()),
        MetadataFilter::Equals { field, value } => {
            validate_field_name(field)?;
            let idx = *next_idx;
            *next_idx += 1;
            bindings.push(PgBindValue::Text(value.clone()));
            Ok(format!("(metadata->>'{field}' = ${idx})"))
        }
        MetadataFilter::In { field, values } => {
            validate_field_name(field)?;
            if values.is_empty() {
                return Ok("FALSE".to_string());
            }
            let idx = *next_idx;
            *next_idx += 1;
            bindings.push(PgBindValue::TextArray(values.clone()));
            // #48: Support BOTH scalar JSONB fields AND JSONB arrays uniformly across backends!
            Ok(format!(
                "((metadata->>'{field}' = ANY(${idx})) OR (jsonb_typeof(metadata->'{field}') = 'array' AND metadata->'{field}' ?| ${idx}))"
            ))
        }
        MetadataFilter::LteInt { field, value } => {
            validate_field_name(field)?;
            let idx = *next_idx;
            *next_idx += 1;
            bindings.push(PgBindValue::Int(*value));
            Ok(format!("((metadata->>'{field}')::BIGINT <= ${idx})"))
        }
        MetadataFilter::And(children) => {
            if children.is_empty() {
                return Ok("TRUE".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_node(child, bindings, next_idx)?);
            }
            Ok(format!("({})", parts.join(" AND ")))
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                return Ok("FALSE".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_node(child, bindings, next_idx)?);
            }
            Ok(format!("({})", parts.join(" OR ")))
        }
    }
}

/// Builds the pgvector HNSW cosine index DDL for `table_name` and `dimensions`.
///
/// pgvector's `vector` HNSW index has a hard ceiling of 2000 dimensions; for larger embeddings
/// (such as OpenAI `text-embedding-3-large` at 3072 dims), this automatically uses a `halfvec`
/// expression index (`(embedding::halfvec(D)) halfvec_cosine_ops`) supporting up to 4000 dims.
pub fn build_pgvector_hnsw_index_sql(table_name: &str, dimensions: usize) -> String {
    if dimensions > 2000 {
        format!(
            "CREATE INDEX IF NOT EXISTS {table_name}_embedding_hnsw_idx ON {table_name} USING hnsw ((embedding::halfvec({dimensions})) halfvec_cosine_ops)"
        )
    } else {
        format!(
            "CREATE INDEX IF NOT EXISTS {table_name}_embedding_hnsw_idx ON {table_name} USING hnsw (embedding vector_cosine_ops)"
        )
    }
}

/// PostgreSQL `pgvector` `VectorStore` backend using DB-level JSONB pre-filtering
/// prior to `<=>` cosine distance ranking.
#[derive(Debug, Clone)]
pub struct PgVectorStore {
    pool: PgPool,
    table_name: String,
}

impl PgVectorStore {
    pub fn new(pool: PgPool, table_name: impl Into<String>) -> Result<Self, RagoError> {
        let table = table_name.into();
        validate_field_name(&table)?;
        Ok(Self {
            pool,
            table_name: table,
        })
    }

    pub async fn ensure_schema(&self, dimensions: usize) -> Result<(), RagoError> {
        let create_sql = format!(
            "CREATE TABLE IF NOT EXISTS {} (
                id TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL,
                content TEXT NOT NULL,
                embedding vector({dimensions}) NOT NULL,
                metadata JSONB NOT NULL DEFAULT '{{}}'::jsonb
            )",
            self.table_name
        );
        sqlx::query(AssertSqlSafe(create_sql))
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("pgvector schema creation failed: {e}")))?;

        // #44 & pgvector >2000 dims: Create HNSW cosine vector index (automatically using
        // `halfvec` expression index when dimensions > 2000), doc_id index, and JSONB GIN index.
        let hnsw_sql = build_pgvector_hnsw_index_sql(&self.table_name, dimensions);
        let doc_idx_sql = format!(
            "CREATE INDEX IF NOT EXISTS {t}_doc_id_idx ON {t} (doc_id)",
            t = self.table_name
        );
        let meta_gin_sql = format!(
            "CREATE INDEX IF NOT EXISTS {t}_metadata_gin_idx ON {t} USING gin (metadata jsonb_path_ops)",
            t = self.table_name
        );
        for idx_sql in [hnsw_sql, doc_idx_sql, meta_gin_sql] {
            sqlx::query(AssertSqlSafe(idx_sql))
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("pgvector index creation failed: {e}")))?;
        }
        Ok(())
    }
}

fn format_pg_vector(v: &[f32]) -> String {
    let inner: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", inner.join(","))
}

#[async_trait]
impl VectorStore for PgVectorStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        let sql = format!(
            "INSERT INTO {} (id, doc_id, content, embedding, metadata)
             VALUES ($1, $2, $3, $4::vector, $5)
             ON CONFLICT (id) DO UPDATE SET
                doc_id = EXCLUDED.doc_id,
                content = EXCLUDED.content,
                embedding = EXCLUDED.embedding,
                metadata = EXCLUDED.metadata",
            self.table_name
        );
        for rec in records {
            let vec_lit = format_pg_vector(&rec.embedding);
            let meta = serde_json::to_value(&rec.metadata)?;
            sqlx::query(AssertSqlSafe(sql.clone()))
                .bind(&rec.id)
                .bind(&rec.doc_id)
                .bind(&rec.text)
                .bind(vec_lit)
                .bind(meta)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("pgvector upsert failed: {e}")))?;
        }
        Ok(())
    }

    async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        filter: &MetadataFilter,
    ) -> Result<Vec<SearchHit>, RagoError> {
        // $1 = query vector, $2 = top_k, $3.. = pre-filter bindings
        let compiled = compile_pg_filter(filter, 3)?;
        let sql = format!(
            "SELECT id, doc_id, content, metadata, (1.0 - (embedding <=> $1::vector))::REAL AS score
             FROM {}
             WHERE {}
             ORDER BY embedding <=> $1::vector ASC
             LIMIT $2",
            self.table_name, compiled.sql_clause
        );

        // pgvector 0.8+: Enable `hnsw.iterative_scan = relaxed_order` on filtered queries inside
        // a short transaction so selective ACL pre-filters never under-return top-K hits.
        let rows = if !matches!(filter, MetadataFilter::None) {
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| RagoError::Storage(format!("pgvector search tx failed: {e}")))?;
            // Best-effort via SAVEPOINT: older pgvector (< 0.8) ignores unknown GUC without aborting tx.
            let _ = sqlx::query("SAVEPOINT rago_hnsw_scan")
                .execute(&mut *tx)
                .await;
            if sqlx::query("SET LOCAL hnsw.iterative_scan = relaxed_order")
                .execute(&mut *tx)
                .await
                .is_err()
            {
                let _ = sqlx::query("ROLLBACK TO SAVEPOINT rago_hnsw_scan")
                    .execute(&mut *tx)
                    .await;
            }
            let _ = sqlx::query("RELEASE SAVEPOINT rago_hnsw_scan")
                .execute(&mut *tx)
                .await;
            let mut query = sqlx::query(AssertSqlSafe(sql))
                .bind(format_pg_vector(query_embedding))
                .bind(i64::try_from(top_k).unwrap_or(10));
            for bind in compiled.bindings {
                query = match bind {
                    PgBindValue::Text(s) => query.bind(s),
                    PgBindValue::TextArray(arr) => query.bind(arr),
                    PgBindValue::Int(n) => query.bind(n),
                };
            }
            let rows = query
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| RagoError::Storage(format!("pgvector search failed: {e}")))?;
            let _ = tx.commit().await;
            rows
        } else {
            let mut query = sqlx::query(AssertSqlSafe(sql))
                .bind(format_pg_vector(query_embedding))
                .bind(i64::try_from(top_k).unwrap_or(10));
            for bind in compiled.bindings {
                query = match bind {
                    PgBindValue::Text(s) => query.bind(s),
                    PgBindValue::TextArray(arr) => query.bind(arr),
                    PgBindValue::Int(n) => query.bind(n),
                };
            }
            query
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("pgvector search failed: {e}")))?
        };

        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let meta_val: serde_json::Value = row
                .try_get("metadata")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let metadata: BTreeMap<String, serde_json::Value> =
                serde_json::from_value(meta_val).unwrap_or_default();
            hits.push(SearchHit {
                id: row
                    .try_get("id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                doc_id: row
                    .try_get("doc_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                text: row
                    .try_get("content")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                score: row
                    .try_get("score")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                metadata,
            });
        }
        Ok(hits)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let sql = format!(
            "DELETE FROM {} WHERE metadata->>'tenant_id' = $1 AND metadata->>'subject_id' = $2",
            self.table_name
        );
        let res = sqlx::query(AssertSqlSafe(sql))
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("pgvector erasure failed: {e}")))?;
        Ok(res.rows_affected())
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        let sql = format!(
            "DELETE FROM {} WHERE doc_id = $1 AND metadata->>'tenant_id' = $2",
            self.table_name
        );
        let res = sqlx::query(AssertSqlSafe(sql))
            .bind(doc_id)
            .bind(tenant_id)
            .execute(&self.pool)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("pgvector delete_by_doc_for_tenant failed: {e}"))
            })?;
        Ok(res.rows_affected())
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let sql = format!("DELETE FROM {} WHERE doc_id = $1", self.table_name);
        let res = sqlx::query(AssertSqlSafe(sql))
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("pgvector delete_by_doc failed: {e}")))?;
        Ok(res.rows_affected())
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let sql = format!("DELETE FROM {} WHERE id = ANY($1)", self.table_name);
        let res = sqlx::query(AssertSqlSafe(sql))
            .bind(ids)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("pgvector delete_by_ids failed: {e}")))?;
        Ok(res.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_nested_acl_filter_to_parameterized_sql_and_blocks_injection() {
        let filter = MetadataFilter::And(vec![
            MetadataFilter::Equals {
                field: "tenant_id".to_string(),
                value: "ministry".to_string(),
            },
            MetadataFilter::In {
                field: "department".to_string(),
                values: vec!["legal".to_string(), "it".to_string()],
            },
            MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: 2,
            },
        ]);

        let compiled = compile_pg_filter(&filter, 3).unwrap();
        assert_eq!(
            compiled.sql_clause,
            "((metadata->>'tenant_id' = $3) AND ((metadata->>'department' = ANY($4)) OR (jsonb_typeof(metadata->'department') = 'array' AND metadata->'department' ?| $4)) AND ((metadata->>'clearance_level')::BIGINT <= $5))"
        );
        assert_eq!(compiled.bindings.len(), 3);

        // SQL injection attempt in field name MUST be rejected!
        let malicious = MetadataFilter::Equals {
            field: "tenant_id'; DROP TABLE chunks;--".to_string(),
            value: "x".to_string(),
        };
        assert!(compile_pg_filter(&malicious, 3).is_err());
    }
}
