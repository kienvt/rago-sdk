use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::{MetadataFilter, RagoError};
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Row, SqlitePool};

use crate::chunker::{ChunkKind, DocumentChunk};
use crate::lexical::{LexicalIndex, tokenize_vietnamese_lexical};
use crate::store::{
    SearchHit, VectorRecord, VectorStore, cosine_similarity, matches_metadata_filter,
};
use crate::sync::{
    ContentCipher, DocumentStatus, DocumentSyncRecord, NoOpContentCipher, SyncLedger, TocTreeIndex,
};
use crate::toc::DocumentOutline;

/// Local-first single-file SQLite Hybrid Knowledge Store combining:
/// - `kb_chunks`: structured chunks (with parent_id, toc_node_id, heading_path, metadata JSON)
/// - `kb_chunks_fts`: SQLite `FTS5` virtual table for exact Vietnamese keyword & code recall
/// - `kb_vectors`: compact little-endian `f32` vector BLOB storage
/// - `kb_outlines`: hierarchical `DocumentOutline` + full document content for TOC/PageIndex navigation
/// - `kb_sync_ledger`: `blake3` incremental sync ledger + document lifecycle status
///
/// Enforces **Pre-Filtered RAG** strictly on BOTH FTS5 and Vector branches, supports optional
/// SQLCipher `PRAGMA key` + application-layer `ContentCipher`, and complete Right-to-Erasure.
#[derive(Clone)]
pub struct SqliteHybridStore {
    pool: SqlitePool,
    cipher: Arc<dyn ContentCipher>,
}

impl SqliteHybridStore {
    /// Connects to a SQLite database file (creating it if missing) or `:memory:`, enables WAL mode,
    /// optionally executes `PRAGMA key` (when linked against SQLCipher), and ensures all 5 tables exist.
    pub async fn connect(path_or_url: &str) -> Result<Self, RagoError> {
        Self::connect_with_options(path_or_url, None, Arc::new(NoOpContentCipher)).await
    }

    pub async fn connect_in_memory() -> Result<Self, RagoError> {
        Self::connect("sqlite::memory:").await
    }

    pub async fn connect_file(path: impl AsRef<Path>) -> Result<Self, RagoError> {
        let url = format!("sqlite://{}", path.as_ref().display());
        Self::connect(&url).await
    }

    pub async fn connect_with_options(
        path_or_url: &str,
        pragma_key: Option<&str>,
        cipher: Arc<dyn ContentCipher>,
    ) -> Result<Self, RagoError> {
        let url = if path_or_url.starts_with("sqlite:") {
            path_or_url.to_string()
        } else {
            format!("sqlite://{path_or_url}")
        };
        let is_memory = url.contains(":memory:");

        let mut opts = SqliteConnectOptions::from_str(&url)
            .map_err(|e| RagoError::Storage(format!("invalid sqlite url: {e}")))?
            .create_if_missing(true);
        if !is_memory {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }

        let max_conns = if is_memory { 1 } else { 8 };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_conns)
            .connect_with(opts)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite hybrid store connect failed: {e}")))?;

        let store = Self { pool, cipher };
        if let Some(key) = pragma_key {
            store.apply_pragma_key(key).await?;
        }
        store.ensure_schema().await?;
        Ok(store)
    }

    pub fn from_pool(pool: SqlitePool) -> Self {
        Self {
            pool,
            cipher: Arc::new(NoOpContentCipher),
        }
    }

    pub fn with_cipher(mut self, cipher: Arc<dyn ContentCipher>) -> Self {
        self.cipher = cipher;
        self
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    async fn apply_pragma_key(&self, key: &str) -> Result<(), RagoError> {
        let escaped = key.replace('\'', "''");
        let sql = format!("PRAGMA key = '{escaped}';");
        sqlx::query(AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed applying SQLite PRAGMA key: {e}")))?;
        Ok(())
    }

    pub async fn ensure_schema(&self) -> Result<(), RagoError> {
        let statements = [
            "CREATE TABLE IF NOT EXISTS kb_chunks (
                chunk_id TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL,
                chunk_index INTEGER NOT NULL DEFAULT 0,
                section TEXT,
                parent_id TEXT,
                toc_node_id TEXT,
                heading_path TEXT,
                page_start INTEGER,
                page_end INTEGER,
                byte_start INTEGER NOT NULL DEFAULT 0,
                byte_end INTEGER NOT NULL DEFAULT 0,
                text TEXT NOT NULL,
                content_hash TEXT NOT NULL DEFAULT '',
                chunk_kind TEXT NOT NULL DEFAULT 'text',
                is_parent INTEGER NOT NULL DEFAULT 0,
                tenant_id TEXT,
                subject_id TEXT,
                metadata_json TEXT NOT NULL DEFAULT '{}'
            )",
            "CREATE INDEX IF NOT EXISTS idx_kb_chunks_doc ON kb_chunks(doc_id)",
            "CREATE INDEX IF NOT EXISTS idx_kb_chunks_subject ON kb_chunks(tenant_id, subject_id)",
            "CREATE VIRTUAL TABLE IF NOT EXISTS kb_chunks_fts USING fts5(
                chunk_id UNINDEXED,
                doc_id UNINDEXED,
                text,
                tokens,
                tokenize = 'unicode61'
            )",
            "CREATE TABLE IF NOT EXISTS kb_vectors (
                chunk_id TEXT PRIMARY KEY,
                doc_id TEXT NOT NULL,
                dims INTEGER NOT NULL,
                embedding BLOB NOT NULL,
                text TEXT NOT NULL,
                tenant_id TEXT,
                subject_id TEXT,
                metadata_json TEXT NOT NULL DEFAULT '{}'
            )",
            "CREATE INDEX IF NOT EXISTS idx_kb_vectors_doc ON kb_vectors(doc_id)",
            "CREATE INDEX IF NOT EXISTS idx_kb_vectors_subject ON kb_vectors(tenant_id, subject_id)",
            "CREATE TABLE IF NOT EXISTS kb_outlines (
                doc_id TEXT PRIMARY KEY,
                doc_title TEXT NOT NULL,
                canonical_code TEXT,
                status TEXT NOT NULL DEFAULT 'active',
                outline_json TEXT NOT NULL,
                full_content TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_kb_outlines_code ON kb_outlines(canonical_code)",
            "CREATE TABLE IF NOT EXISTS kb_sync_ledger (
                doc_id TEXT PRIMARY KEY,
                content_hash TEXT NOT NULL,
                metadata_hash TEXT NOT NULL DEFAULT '',
                tenant_id TEXT,
                subject_id TEXT,
                chunk_hashes_json TEXT NOT NULL DEFAULT '{}',
                status TEXT NOT NULL DEFAULT 'active',
                effective_from TEXT,
                effective_to TEXT,
                updated_at TEXT NOT NULL
            )",
        ];

        for stmt in statements {
            sqlx::query(stmt).execute(&self.pool).await.map_err(|e| {
                RagoError::Storage(format!("sqlite hybrid schema init failed: {e}"))
            })?;
        }
        // Idempotent schema upgrades for existing v0.1.0 SQLite databases (S15, S16, #62).
        // MUST execute BEFORE creating indexes that reference newly added columns (`tenant_id`, `subject_id`)!
        for alter in [
            "ALTER TABLE kb_sync_ledger ADD COLUMN metadata_hash TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE kb_sync_ledger ADD COLUMN tenant_id TEXT",
            "ALTER TABLE kb_sync_ledger ADD COLUMN subject_id TEXT",
        ] {
            let _ = sqlx::query(alter).execute(&self.pool).await;
        }
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_kb_sync_subject ON kb_sync_ledger(tenant_id, subject_id)",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite sync index init failed: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl LexicalIndex for SqliteHybridStore {
    async fn upsert_chunks(&self, chunks: Vec<DocumentChunk>) -> Result<(), RagoError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite begin tx failed: {e}")))?;

        for chunk in chunks {
            let tenant_id = chunk.metadata.get("tenant_id").and_then(value_to_string);
            let subject_id = chunk.metadata.get("subject_id").and_then(value_to_string);
            let metadata_json = serde_json::to_string(&chunk.metadata)?;
            let stored_text = self.cipher.encrypt(&chunk.text)?;
            let fts_tokens = tokenize_vietnamese_lexical(&chunk.text).join(" ");
            let chunk_kind_str = serde_json::to_string(&chunk.chunk_kind)
                .unwrap_or_else(|_| "\"text\"".to_string())
                .trim_matches('"')
                .to_string();

            sqlx::query(
                "INSERT INTO kb_chunks (
                    chunk_id, doc_id, chunk_index, section, parent_id, toc_node_id, heading_path,
                    page_start, page_end, byte_start, byte_end, text, content_hash, chunk_kind,
                    is_parent, tenant_id, subject_id, metadata_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 ON CONFLICT(chunk_id) DO UPDATE SET
                    doc_id = excluded.doc_id,
                    chunk_index = excluded.chunk_index,
                    section = excluded.section,
                    parent_id = excluded.parent_id,
                    toc_node_id = excluded.toc_node_id,
                    heading_path = excluded.heading_path,
                    page_start = excluded.page_start,
                    page_end = excluded.page_end,
                    byte_start = excluded.byte_start,
                    byte_end = excluded.byte_end,
                    text = excluded.text,
                    content_hash = excluded.content_hash,
                    chunk_kind = excluded.chunk_kind,
                    is_parent = excluded.is_parent,
                    tenant_id = excluded.tenant_id,
                    subject_id = excluded.subject_id,
                    metadata_json = excluded.metadata_json",
            )
            .bind(&chunk.chunk_id)
            .bind(&chunk.doc_id)
            .bind(chunk.chunk_index as i64)
            .bind(&chunk.section)
            .bind(&chunk.parent_id)
            .bind(&chunk.toc_node_id)
            .bind(&chunk.heading_path)
            .bind(chunk.page_range.map(|(s, _)| s as i64))
            .bind(chunk.page_range.map(|(_, e)| e as i64))
            .bind(chunk.byte_range.0 as i64)
            .bind(chunk.byte_range.1 as i64)
            .bind(&stored_text)
            .bind(&chunk.content_hash)
            .bind(&chunk_kind_str)
            .bind(if chunk.is_parent { 1i64 } else { 0i64 })
            .bind(&tenant_id)
            .bind(&subject_id)
            .bind(&metadata_json)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite upsert chunk failed: {e}")))?;

            // Keep FTS5 synchronized (skip parent chunks from direct search index).
            sqlx::query("DELETE FROM kb_chunks_fts WHERE chunk_id = ?1")
                .bind(&chunk.chunk_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite fts cleanup failed: {e}")))?;

            if !chunk.is_parent {
                sqlx::query(
                    "INSERT INTO kb_chunks_fts (chunk_id, doc_id, text, tokens) VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(&chunk.chunk_id)
                .bind(&chunk.doc_id)
                .bind(&chunk.text)
                .bind(&fts_tokens)
                .execute(&mut *tx)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite fts insert failed: {e}")))?;
            }
        }

        tx.commit()
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite commit chunks failed: {e}")))?;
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
        let tokens = tokenize_vietnamese_lexical(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        // Build safe FTS5 OR expression quoting every token to avoid FTS syntax injection.
        let mut unique: Vec<String> = Vec::new();
        for tok in tokens {
            let escaped = tok.replace('"', "");
            if !escaped.is_empty() && !unique.contains(&escaped) {
                unique.push(escaped);
            }
        }
        if unique.is_empty() {
            return Ok(Vec::new());
        }
        let match_expr = unique
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" OR ");

        // Compile SQLite JSON pre-filter with explicit ?3.. indices so unauthorized rows are rejected BEFORE LIMIT!
        let (where_sql, bindings) = compile_sqlite_filter(filter, "c.metadata_json", 3)?;
        let sql = format!(
            "SELECT c.chunk_id, c.doc_id, c.text, c.metadata_json, (-bm25(kb_chunks_fts)) AS score
             FROM kb_chunks_fts
             INNER JOIN kb_chunks c ON c.chunk_id = kb_chunks_fts.chunk_id
             WHERE kb_chunks_fts MATCH ?1 AND c.is_parent = 0 AND ({where_sql})
             ORDER BY bm25(kb_chunks_fts) ASC
             LIMIT ?2"
        );

        let mut q = sqlx::query(AssertSqlSafe(sql))
            .bind(&match_expr)
            .bind(top_k as i64);
        for bind in bindings {
            q = match bind {
                SqliteBind::Text(s) => q.bind(s),
                SqliteBind::Int(i) => q.bind(i),
            };
        }

        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite fts5 search failed: {e}")))?;

        let mut hits = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_text: String = row
                .try_get("text")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let text = self.cipher.decrypt(&raw_text)?;
            let meta_str: String = row
                .try_get("metadata_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let metadata: BTreeMap<String, Value> =
                serde_json::from_str(&meta_str).unwrap_or_default();
            // Defense-in-depth double-check against exact MetadataFilter semantics (including JSON arrays).
            if !matches_metadata_filter(&metadata, filter) {
                continue;
            }
            let score_f64: f64 = row
                .try_get("score")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            hits.push(SearchHit {
                id: row
                    .try_get("chunk_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                doc_id: row
                    .try_get("doc_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                text,
                score: (score_f64 as f32).max(0.0001),
                metadata,
            });
        }
        Ok(hits)
    }

    async fn get_chunk_by_id(&self, chunk_id: &str) -> Result<Option<DocumentChunk>, RagoError> {
        let row = sqlx::query(
            "SELECT chunk_id, doc_id, chunk_index, section, parent_id, toc_node_id, heading_path,
                    page_start, page_end, byte_start, byte_end, text, content_hash, chunk_kind,
                    is_parent, metadata_json
             FROM kb_chunks WHERE chunk_id = ?1",
        )
        .bind(chunk_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite get chunk failed: {e}")))?;

        let Some(row) = row else {
            return Ok(None);
        };
        let raw_text: String = row
            .try_get("text")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let text = self.cipher.decrypt(&raw_text)?;
        let meta_str: String = row
            .try_get("metadata_json")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let metadata: BTreeMap<String, Value> = serde_json::from_str(&meta_str).unwrap_or_default();
        let page_start: Option<i64> = row.try_get("page_start").ok().flatten();
        let page_end: Option<i64> = row.try_get("page_end").ok().flatten();
        let kind_str: String = row
            .try_get("chunk_kind")
            .unwrap_or_else(|_| "text".to_string());
        let chunk_kind: ChunkKind =
            serde_json::from_str(&format!("\"{kind_str}\"")).unwrap_or(ChunkKind::Text);
        let is_parent_int: i64 = row.try_get("is_parent").unwrap_or(0);

        Ok(Some(DocumentChunk {
            chunk_id: row
                .try_get("chunk_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            doc_id: row
                .try_get("doc_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            chunk_index: row.try_get::<i64, _>("chunk_index").unwrap_or(0).max(0) as usize,
            section: row.try_get("section").ok().flatten(),
            text,
            metadata,
            parent_id: row.try_get("parent_id").ok().flatten(),
            toc_node_id: row.try_get("toc_node_id").ok().flatten(),
            heading_path: row.try_get("heading_path").ok().flatten(),
            page_range: page_start.zip(page_end).map(|(s, e)| (s as u32, e as u32)),
            byte_range: (
                row.try_get::<i64, _>("byte_start").unwrap_or(0).max(0) as usize,
                row.try_get::<i64, _>("byte_end").unwrap_or(0).max(0) as usize,
            ),
            content_hash: row.try_get("content_hash").unwrap_or_default(),
            chunk_kind,
            is_parent: is_parent_int != 0,
        }))
    }

    async fn delete_by_ids(&self, chunk_ids: &[String]) -> Result<u64, RagoError> {
        let mut removed = 0u64;
        for id in chunk_ids {
            let res = sqlx::query("DELETE FROM kb_chunks WHERE chunk_id = ?1")
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite delete chunk failed: {e}")))?;
            removed += res.rows_affected();
            let _ = sqlx::query("DELETE FROM kb_chunks_fts WHERE chunk_id = ?1")
                .bind(id)
                .execute(&self.pool)
                .await;
        }
        Ok(removed)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let res = sqlx::query("DELETE FROM kb_chunks WHERE doc_id = ?1")
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite delete doc chunks failed: {e}")))?;
        let _ = sqlx::query("DELETE FROM kb_chunks_fts WHERE doc_id = ?1")
            .bind(doc_id)
            .execute(&self.pool)
            .await;
        Ok(res.rows_affected())
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let rows =
            sqlx::query("SELECT chunk_id FROM kb_chunks WHERE tenant_id = ?1 AND subject_id = ?2")
                .bind(tenant_id)
                .bind(subject_id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite subject lookup failed: {e}")))?;

        let ids: Vec<String> = rows
            .into_iter()
            .filter_map(|r| r.try_get::<String, _>("chunk_id").ok())
            .collect();
        LexicalIndex::delete_by_ids(self, &ids).await
    }
}

#[async_trait]
impl VectorStore for SqliteHybridStore {
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), RagoError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite vector begin tx failed: {e}")))?;

        for rec in records {
            let blob = encode_f32_blob(&rec.embedding);
            let metadata_json = serde_json::to_string(&rec.metadata)?;
            let tenant_id = rec.metadata.get("tenant_id").and_then(value_to_string);
            let subject_id = rec.metadata.get("subject_id").and_then(value_to_string);
            let stored_text = self.cipher.encrypt(&rec.text)?;

            sqlx::query(
                "INSERT INTO kb_vectors (chunk_id, doc_id, dims, embedding, text, tenant_id, subject_id, metadata_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(chunk_id) DO UPDATE SET
                    doc_id = excluded.doc_id,
                    dims = excluded.dims,
                    embedding = excluded.embedding,
                    text = excluded.text,
                    tenant_id = excluded.tenant_id,
                    subject_id = excluded.subject_id,
                    metadata_json = excluded.metadata_json",
            )
            .bind(&rec.id)
            .bind(&rec.doc_id)
            .bind(rec.embedding.len() as i64)
            .bind(&blob)
            .bind(&stored_text)
            .bind(&tenant_id)
            .bind(&subject_id)
            .bind(&metadata_json)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite vector upsert failed: {e}")))?;
        }

        tx.commit()
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite vector commit failed: {e}")))?;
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

        // PRE-FILTER inside SQLite BEFORE deserializing vectors or scoring cosine similarity!
        let (where_sql, bindings) = compile_sqlite_filter(filter, "metadata_json", 1)?;
        let sql = format!(
            "SELECT chunk_id, doc_id, embedding, text, metadata_json
             FROM kb_vectors
             WHERE ({where_sql})"
        );
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for bind in bindings {
            q = match bind {
                SqliteBind::Text(s) => q.bind(s),
                SqliteBind::Int(i) => q.bind(i),
            };
        }

        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite vector search failed: {e}")))?;

        let mut scored = Vec::new();
        for row in rows {
            let meta_str: String = row
                .try_get("metadata_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let metadata: BTreeMap<String, Value> =
                serde_json::from_str(&meta_str).unwrap_or_default();
            if !matches_metadata_filter(&metadata, filter) {
                continue;
            }
            let blob: Vec<u8> = row
                .try_get("embedding")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let vec = decode_f32_blob(&blob);
            let score = cosine_similarity(query_embedding, &vec);
            let raw_text: String = row
                .try_get("text")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let text = self.cipher.decrypt(&raw_text)?;
            scored.push(SearchHit {
                id: row
                    .try_get("chunk_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                doc_id: row
                    .try_get("doc_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                text,
                score,
                metadata,
            });
        }

        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.truncate(top_k);
        Ok(scored)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        // Erase across ALL SQLite KB tables (chunks + FTS5 + vectors) for complete Right-to-Erasure!
        let _ = LexicalIndex::delete_by_subject(self, tenant_id, subject_id).await?;
        let res = sqlx::query("DELETE FROM kb_vectors WHERE tenant_id = ?1 AND subject_id = ?2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&self.pool)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("sqlite vector subject erasure failed: {e}"))
            })?;
        Ok(res.rows_affected())
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let res = sqlx::query("DELETE FROM kb_vectors WHERE doc_id = ?1")
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite delete doc vectors failed: {e}")))?;
        Ok(res.rows_affected())
    }

    async fn delete_by_doc_for_tenant(
        &self,
        tenant_id: &str,
        doc_id: &str,
    ) -> Result<u64, RagoError> {
        let res = sqlx::query("DELETE FROM kb_vectors WHERE doc_id = ?1 AND tenant_id = ?2")
            .bind(doc_id)
            .bind(tenant_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite delete doc vectors failed: {e}")))?;
        Ok(res.rows_affected())
    }

    async fn delete_by_ids(&self, ids: &[String]) -> Result<u64, RagoError> {
        let mut removed = 0u64;
        for id in ids {
            let res = sqlx::query("DELETE FROM kb_vectors WHERE chunk_id = ?1")
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite delete vector failed: {e}")))?;
            removed += res.rows_affected();
        }
        Ok(removed)
    }
}

#[async_trait]
impl TocTreeIndex for SqliteHybridStore {
    async fn upsert_outline(
        &self,
        outline: DocumentOutline,
        full_content: String,
        status: DocumentStatus,
    ) -> Result<(), RagoError> {
        let outline_json = serde_json::to_string(&outline)?;
        let stored_content = self.cipher.encrypt(&full_content)?;
        let status_str = serde_json::to_string(&status)
            .unwrap_or_else(|_| "\"active\"".to_string())
            .trim_matches('"')
            .to_string();
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            "INSERT INTO kb_outlines (doc_id, doc_title, canonical_code, status, outline_json, full_content, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(doc_id) DO UPDATE SET
                doc_title = excluded.doc_title,
                canonical_code = excluded.canonical_code,
                status = excluded.status,
                outline_json = excluded.outline_json,
                full_content = excluded.full_content,
                updated_at = excluded.updated_at",
        )
        .bind(&outline.doc_id)
        .bind(&outline.doc_title)
        .bind(&outline.canonical_code)
        .bind(&status_str)
        .bind(&outline_json)
        .bind(&stored_content)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite upsert outline failed: {e}")))?;
        Ok(())
    }

    async fn get_outline(&self, doc_id: &str) -> Result<Option<DocumentOutline>, RagoError> {
        let row = sqlx::query("SELECT outline_json FROM kb_outlines WHERE doc_id = ?1")
            .bind(doc_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite get outline failed: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let raw: String = row
            .try_get("outline_json")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let outline: DocumentOutline = serde_json::from_str(&raw)?;
        Ok(Some(outline))
    }

    async fn find_outline_by_code(
        &self,
        canonical_code: &str,
    ) -> Result<Option<DocumentOutline>, RagoError> {
        let row = sqlx::query(
            "SELECT outline_json FROM kb_outlines WHERE LOWER(canonical_code) = LOWER(?1) LIMIT 1",
        )
        .bind(canonical_code)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite find outline failed: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let raw: String = row
            .try_get("outline_json")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        Ok(Some(serde_json::from_str(&raw)?))
    }

    async fn get_section_text(
        &self,
        doc_id: &str,
        toc_node_id: &str,
    ) -> Result<Option<String>, RagoError> {
        let row =
            sqlx::query("SELECT outline_json, full_content FROM kb_outlines WHERE doc_id = ?1")
                .bind(doc_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite get section failed: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let raw_outline: String = row
            .try_get("outline_json")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let raw_content: String = row
            .try_get("full_content")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let content = self.cipher.decrypt(&raw_content)?;
        let outline: DocumentOutline = serde_json::from_str(&raw_outline)?;
        let Some(node) = outline.find_node(toc_node_id) else {
            return Ok(None);
        };
        Ok(Some(outline.slice_section_text(&content, node).to_string()))
    }

    async fn list_outlines(&self) -> Result<Vec<DocumentOutline>, RagoError> {
        let rows = sqlx::query("SELECT outline_json FROM kb_outlines ORDER BY doc_id ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite list outlines failed: {e}")))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if let Ok(raw) = row.try_get::<String, _>("outline_json")
                && let Ok(parsed) = serde_json::from_str::<DocumentOutline>(&raw)
            {
                out.push(parsed);
            }
        }
        Ok(out)
    }

    async fn delete_outline(&self, doc_id: &str) -> Result<(), RagoError> {
        sqlx::query("DELETE FROM kb_outlines WHERE doc_id = ?1")
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite delete outline failed: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl SyncLedger for SqliteHybridStore {
    async fn get_sync_record(&self, doc_id: &str) -> Result<Option<DocumentSyncRecord>, RagoError> {
        let row = sqlx::query(
            "SELECT doc_id, content_hash, metadata_hash, tenant_id, subject_id, chunk_hashes_json, status, effective_from, effective_to, updated_at
             FROM kb_sync_ledger WHERE doc_id = ?1",
        )
        .bind(doc_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite get sync record failed: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let hashes_str: String = row
            .try_get("chunk_hashes_json")
            .unwrap_or_else(|_| "{}".to_string());
        let status_str: String = row
            .try_get("status")
            .unwrap_or_else(|_| "active".to_string());
        let updated_str: String = row.try_get("updated_at").unwrap_or_default();
        let updated_at = DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());

        Ok(Some(DocumentSyncRecord {
            doc_id: row
                .try_get("doc_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            content_hash: row
                .try_get("content_hash")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            metadata_hash: row.try_get("metadata_hash").unwrap_or_default(),
            tenant_id: row.try_get("tenant_id").ok().flatten(),
            subject_id: row.try_get("subject_id").ok().flatten(),
            chunk_hashes: serde_json::from_str(&hashes_str).unwrap_or_default(),
            status: serde_json::from_str(&format!("\"{status_str}\""))
                .unwrap_or(DocumentStatus::Active),
            effective_from: row.try_get("effective_from").ok().flatten(),
            effective_to: row.try_get("effective_to").ok().flatten(),
            updated_at,
        }))
    }

    async fn upsert_sync_record(&self, record: DocumentSyncRecord) -> Result<(), RagoError> {
        let hashes_json = serde_json::to_string(&record.chunk_hashes)?;
        let status_str = serde_json::to_string(&record.status)
            .unwrap_or_else(|_| "\"active\"".to_string())
            .trim_matches('"')
            .to_string();
        let updated_at = record.updated_at.to_rfc3339();
        sqlx::query(
            "INSERT INTO kb_sync_ledger (doc_id, content_hash, metadata_hash, tenant_id, subject_id, chunk_hashes_json, status, effective_from, effective_to, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(doc_id) DO UPDATE SET
                content_hash = excluded.content_hash,
                metadata_hash = excluded.metadata_hash,
                tenant_id = excluded.tenant_id,
                subject_id = excluded.subject_id,
                chunk_hashes_json = excluded.chunk_hashes_json,
                status = excluded.status,
                effective_from = excluded.effective_from,
                effective_to = excluded.effective_to,
                updated_at = excluded.updated_at",
        )
        .bind(&record.doc_id)
        .bind(&record.content_hash)
        .bind(&record.metadata_hash)
        .bind(&record.tenant_id)
        .bind(&record.subject_id)
        .bind(&hashes_json)
        .bind(&status_str)
        .bind(&record.effective_from)
        .bind(&record.effective_to)
        .bind(&updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite upsert sync record failed: {e}")))?;
        Ok(())
    }

    async fn delete_sync_record(&self, doc_id: &str) -> Result<(), RagoError> {
        sqlx::query("DELETE FROM kb_sync_ledger WHERE doc_id = ?1")
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite delete sync record failed: {e}")))?;
        Ok(())
    }

    async fn list_doc_ids_by_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<Vec<String>, RagoError> {
        let rows = sqlx::query(
            "SELECT doc_id FROM kb_sync_ledger WHERE tenant_id = ?1 AND subject_id = ?2",
        )
        .bind(tenant_id)
        .bind(subject_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite list sync docs failed: {e}")))?;
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            if let Ok(doc_id) = row.try_get::<String, _>("doc_id") {
                ids.push(doc_id);
            }
        }
        Ok(ids)
    }
}

pub(crate) enum SqliteBind {
    Text(String),
    Int(i64),
}

pub(crate) fn validate_sql_field_name(field: &str) -> Result<(), RagoError> {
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

/// Compiles a `MetadataFilter` into a parameterized SQLite `json_extract` WHERE clause
/// using explicit `?{start_idx}` positional placeholders so unauthorized rows are rejected
/// inside SQLite BEFORE FTS5, vector, or graph CTE ranking.
pub(crate) fn compile_sqlite_filter(
    filter: &MetadataFilter,
    json_col: &str,
    start_idx: usize,
) -> Result<(String, Vec<SqliteBind>), RagoError> {
    let mut bindings = Vec::new();
    let mut next_idx = start_idx.max(1);
    let sql = compile_sqlite_node(filter, json_col, &mut bindings, &mut next_idx)?;
    Ok((sql, bindings))
}

fn compile_sqlite_node(
    filter: &MetadataFilter,
    json_col: &str,
    bindings: &mut Vec<SqliteBind>,
    next_idx: &mut usize,
) -> Result<String, RagoError> {
    match filter {
        MetadataFilter::None => Ok("1 = 1".to_string()),
        MetadataFilter::Equals { field, value } => {
            validate_sql_field_name(field)?;
            let idx = *next_idx;
            *next_idx += 1;
            bindings.push(SqliteBind::Text(value.clone()));
            Ok(format!(
                "(CAST(json_extract({json_col}, '$.\"{field}\"') AS TEXT) = ?{idx})"
            ))
        }
        MetadataFilter::In { field, values } => {
            validate_sql_field_name(field)?;
            if values.is_empty() {
                return Ok("0 = 1".to_string());
            }
            let mut scalar_ph = Vec::with_capacity(values.len());
            for v in values {
                let idx = *next_idx;
                *next_idx += 1;
                scalar_ph.push(format!("?{idx}"));
                bindings.push(SqliteBind::Text(v.clone()));
            }
            let mut array_ph = Vec::with_capacity(values.len());
            for v in values {
                let idx = *next_idx;
                *next_idx += 1;
                array_ph.push(format!("?{idx}"));
                bindings.push(SqliteBind::Text(v.clone()));
            }
            Ok(format!(
                "(CAST(json_extract({json_col}, '$.\"{field}\"') AS TEXT) IN ({}) \
                 OR (json_type({json_col}, '$.\"{field}\"') = 'array' AND EXISTS ( \
                     SELECT 1 FROM json_each({json_col}, '$.\"{field}\"') je WHERE CAST(je.value AS TEXT) IN ({}) \
                 )))",
                scalar_ph.join(", "),
                array_ph.join(", ")
            ))
        }
        MetadataFilter::LteInt { field, value } => {
            validate_sql_field_name(field)?;
            let idx = *next_idx;
            *next_idx += 1;
            bindings.push(SqliteBind::Int(*value));
            Ok(format!(
                "(json_extract({json_col}, '$.\"{field}\"') IS NOT NULL AND CAST(json_extract({json_col}, '$.\"{field}\"') AS INTEGER) <= ?{idx})"
            ))
        }
        MetadataFilter::And(children) => {
            if children.is_empty() {
                return Ok("1 = 1".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_sqlite_node(child, json_col, bindings, next_idx)?);
            }
            Ok(format!("({})", parts.join(" AND ")))
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                return Ok("0 = 1".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_sqlite_node(child, json_col, bindings, next_idx)?);
            }
            Ok(format!("({})", parts.join(" OR ")))
        }
    }
}

fn encode_f32_blob(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for &v in vec {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn decode_f32_blob(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&chunk| f32::from_le_bytes(chunk))
        .collect()
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
