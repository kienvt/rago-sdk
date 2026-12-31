use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::{
    AuditRecord, DataClassification, ErasureReport, MemoryRecord, Message, RagoError, Role,
    RunCheckpoint, RunQuery, RunRecord, SessionOwner, SessionSummary, Storage, TaintLevel,
    TokenUsage,
};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use crate::memory::MemoryEntry;

/// Durable SQLite storage backend (`sqlx`) with WAL mode and automatic migrations
/// for single-node, CLI, and TUI deployments.
#[derive(Debug, Clone)]
pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    /// Connects to a SQLite database URL (e.g. `sqlite::memory:` or `sqlite:///tmp/rago.db?mode=rwc`),
    /// enables WAL mode + foreign keys, and runs embedded schema migrations automatically.
    pub async fn connect(url: &str) -> Result<Self, RagoError> {
        let is_memory = url.contains(":memory:");
        let mut opts = SqliteConnectOptions::from_str(url)
            .map_err(|e| RagoError::Storage(format!("invalid sqlite url: {e}")))?
            .create_if_missing(true)
            .foreign_keys(true);
        if !is_memory {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }

        let max_conns = if is_memory { 1 } else { 8 };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_conns)
            .connect_with(opts)
            .await
            .map_err(|e| RagoError::Storage(format!("failed connecting to sqlite: {e}")))?;

        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    pub async fn connect_file(path: impl AsRef<std::path::Path>) -> Result<Self, RagoError> {
        let opts = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await
            .map_err(|e| RagoError::Storage(format!("failed opening sqlite file: {e}")))?;

        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    async fn migrate(&self) -> Result<(), RagoError> {
        sqlx::migrate!("./migrations/sqlite")
            .run(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite migration failed: {e}")))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS session_vaults (
                tenant_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                subject_key TEXT NOT NULL DEFAULT '',
                encrypted_blob BLOB NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (tenant_id, session_id, subject_key)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite session_vaults init failed: {e}")))?;
        Ok(())
    }

    pub async fn journal_mode(&self) -> Result<String, RagoError> {
        let row = sqlx::query("PRAGMA journal_mode;")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("pragma query failed: {e}")))?;
        let mode: String = row
            .try_get(0)
            .map_err(|e| RagoError::Storage(format!("pragma read failed: {e}")))?;
        Ok(mode)
    }

    pub async fn append_message_with_subject(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.append_message_with_scope(
            session_id,
            tenant_id,
            subject_id,
            DataClassification::Level1Public,
            msg,
        )
        .await
    }

    pub async fn append_message_with_scope(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.insert_message(
            session_id,
            tenant_id,
            subject_id,
            data_classification,
            None,
            msg,
        )
        .await
    }

    async fn insert_message(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        run_id: Option<&str>,
        msg: &Message,
    ) -> Result<(), RagoError> {
        let role = role_to_str(msg.role);
        let content_json = serde_json::to_string(&msg.content)?;
        let created_at = msg.timestamp.to_rfc3339();
        let level = i64::from(u8::from(data_classification));

        sqlx::query(
            "INSERT INTO sessions (session_id, tenant_id, subject_id, data_classification, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(session_id) DO UPDATE SET
               data_classification = MAX(sessions.data_classification, excluded.data_classification)",
        )
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(level)
        .bind(&created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed inserting session: {e}")))?;

        sqlx::query(
            "INSERT INTO messages (session_id, tenant_id, subject_id, role, content_json, created_at, run_id)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(role)
        .bind(content_json)
        .bind(created_at)
        .bind(run_id)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed inserting message: {e}")))?;

        Ok(())
    }

    pub async fn save_checkpoint_with_subject(
        &self,
        cp: &RunCheckpoint,
        subject_id: Option<&str>,
    ) -> Result<(), RagoError> {
        let state_json = serde_json::to_string(&cp.state_json)?;
        let taint = taint_to_int(cp.taint);
        let classification = i64::from(u8::from(cp.data_classification));
        let created_at = cp.created_at.to_rfc3339();

        let eff_subject = subject_id.or(cp.subject_id.as_deref());
        sqlx::query(
            "INSERT INTO run_checkpoints
             (checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(checkpoint_id) DO UPDATE SET
               subject_id = COALESCE(excluded.subject_id, run_checkpoints.subject_id),
               state_json = excluded.state_json,
               taint = excluded.taint,
               data_classification = excluded.data_classification",
        )
        .bind(&cp.checkpoint_id)
        .bind(&cp.run_id)
        .bind(&cp.session_id)
        .bind(&cp.tenant_id)
        .bind(eff_subject)
        .bind(&cp.agent_id)
        .bind(state_json)
        .bind(taint)
        .bind(classification)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving checkpoint: {e}")))?;

        Ok(())
    }

    pub async fn delete_checkpoint(&self, checkpoint_id: &str) -> Result<bool, RagoError> {
        let res = sqlx::query("DELETE FROM run_checkpoints WHERE checkpoint_id = ?")
            .bind(checkpoint_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed deleting checkpoint: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn save_memory(&self, entry: &MemoryEntry) -> Result<(), RagoError> {
        let value_json = serde_json::to_string(&entry.value)?;
        sqlx::query(
            "INSERT INTO memories (memory_id, tenant_id, subject_id, agent_id, key, value_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(memory_id) DO UPDATE SET value_json = excluded.value_json",
        )
        .bind(&entry.memory_id)
        .bind(&entry.tenant_id)
        .bind(&entry.subject_id)
        .bind(&entry.agent_id)
        .bind(&entry.key)
        .bind(value_json)
        .bind(entry.created_at.to_rfc3339())
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving memory: {e}")))?;
        Ok(())
    }

    pub async fn list_memories(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<Vec<MemoryEntry>, RagoError> {
        let rows = sqlx::query(
            "SELECT memory_id, tenant_id, subject_id, agent_id, key, value_json, created_at
             FROM memories
             WHERE tenant_id = ? AND subject_id = ?
             ORDER BY created_at ASC",
        )
        .bind(tenant_id)
        .bind(subject_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing memories: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let value_str: String = row
                .try_get("value_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let created_str: String = row
                .try_get("created_at")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let created_at = DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push(MemoryEntry {
                memory_id: row
                    .try_get("memory_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                tenant_id: row
                    .try_get("tenant_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                subject_id: row
                    .try_get("subject_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                agent_id: row
                    .try_get("agent_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                key: row
                    .try_get("key")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                value: serde_json::from_str(&value_str)?,
                created_at,
            });
        }
        Ok(out)
    }

    pub async fn list_audit_logs(&self, tenant_id: &str) -> Result<Vec<AuditRecord>, RagoError> {
        let rows = sqlx::query(
            "SELECT event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json
             FROM audit_logs
             WHERE tenant_id = ?
             ORDER BY seq_no ASC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing audit logs: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let ts_str: String = row
                .try_get("timestamp")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let details_str: String = row
                .try_get("details_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let timestamp = DateTime::parse_from_rfc3339(&ts_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push(AuditRecord {
                event_id: row
                    .try_get("event_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                timestamp,
                tenant_id: row
                    .try_get("tenant_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                run_id: row
                    .try_get("run_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                actor: row
                    .try_get("actor")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                action: row
                    .try_get("action")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                outcome: row
                    .try_get("outcome")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                details: serde_json::from_str(&details_str)?,
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl Storage for SqliteStore {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError> {
        self.append_message_with_subject(session_id, "default", None, msg)
            .await
    }

    async fn append_message_scoped(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.append_message_with_scope(session_id, tenant_id, subject_id, data_classification, msg)
            .await
    }

    async fn append_run_message(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        run_id: &str,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.insert_message(
            session_id,
            tenant_id,
            subject_id,
            data_classification,
            Some(run_id),
            msg,
        )
        .await
    }

    async fn list_run_messages(
        &self,
        tenant_id: &str,
        run_id: &str,
    ) -> Result<Vec<Message>, RagoError> {
        let rows = sqlx::query("SELECT role, content_json, created_at FROM messages WHERE tenant_id = ?1 AND run_id = ?2 ORDER BY id ASC")
            .bind(tenant_id)
            .bind(run_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed listing run messages: {e}")))?;
        rows.iter().map(row_to_message).collect()
    }

    async fn list_sessions(
        &self,
        tenant_id: &str,
        subject_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionSummary>, RagoError> {
        let failed = |e: sqlx::Error| RagoError::Storage(format!("failed listing sessions: {e}"));
        let rows = sqlx::query(
            "SELECT s.session_id, s.tenant_id, s.subject_id, s.created_at,
                    COUNT(m.id) AS message_count,
                    COALESCE(MAX(m.created_at), s.created_at) AS last_activity_at
             FROM sessions s
             LEFT JOIN messages m ON m.session_id = s.session_id AND m.tenant_id = s.tenant_id
             WHERE s.tenant_id = ?1 AND (?2 IS NULL OR s.subject_id = ?2)
             GROUP BY s.session_id, s.tenant_id, s.subject_id, s.created_at
             ORDER BY last_activity_at DESC, s.session_id
             LIMIT ?3 OFFSET ?4",
        )
        .bind(tenant_id)
        .bind(subject_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(failed)?;
        rows.iter()
            .map(|row| {
                Ok(SessionSummary {
                    session_id: row.try_get("session_id").map_err(failed)?,
                    tenant_id: row.try_get("tenant_id").map_err(failed)?,
                    subject_id: row.try_get("subject_id").map_err(failed)?,
                    message_count: u64::try_from(
                        row.try_get::<i64, _>("message_count").map_err(failed)?,
                    )
                    .unwrap_or(0),
                    created_at: time_column(row, "created_at")?,
                    last_activity_at: time_column(row, "last_activity_at")?,
                })
            })
            .collect()
    }

    async fn delete_session(&self, tenant_id: &str, session_id: &str) -> Result<bool, RagoError> {
        let failed = |e: sqlx::Error| RagoError::Storage(format!("failed deleting session: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let mut deleted = 0;
        deleted += sqlx::query("DELETE FROM messages WHERE tenant_id = ?1 AND session_id = ?2")
            .bind(tenant_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        deleted +=
            sqlx::query("DELETE FROM run_checkpoints WHERE tenant_id = ?1 AND session_id = ?2")
                .bind(tenant_id)
                .bind(session_id)
                .execute(&mut *tx)
                .await
                .map_err(failed)?
                .rows_affected();
        deleted += sqlx::query("DELETE FROM runs WHERE tenant_id = ?1 AND session_id = ?2")
            .bind(tenant_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        deleted +=
            sqlx::query("DELETE FROM session_vaults WHERE tenant_id = ?1 AND session_id = ?2")
                .bind(tenant_id)
                .bind(session_id)
                .execute(&mut *tx)
                .await
                .map_err(failed)?
                .rows_affected();
        deleted += sqlx::query("DELETE FROM sessions WHERE tenant_id = ?1 AND session_id = ?2")
            .bind(tenant_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        tx.commit().await.map_err(failed)?;
        Ok(deleted > 0)
    }

    async fn delete_inactive_sessions(
        &self,
        tenant_id: Option<&str>,
        cutoff: DateTime<Utc>,
    ) -> Result<u64, RagoError> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT s.tenant_id, s.session_id FROM sessions s
             WHERE (?1 IS NULL OR s.tenant_id = ?1)
               AND s.created_at < ?2
               AND NOT EXISTS (SELECT 1 FROM messages m
                               WHERE m.session_id = s.session_id AND m.created_at >= ?2)
               AND NOT EXISTS (SELECT 1 FROM runs r
                               WHERE r.tenant_id = s.tenant_id AND r.session_id = s.session_id
                                 AND r.updated_at >= ?2)",
        )
        .bind(tenant_id)
        .bind(cutoff.to_rfc3339())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing inactive sessions: {e}")))?;
        let mut deleted = 0;
        for (tenant_id, session_id) in rows {
            deleted += u64::from(Storage::delete_session(self, &tenant_id, &session_id).await?);
        }
        Ok(deleted)
    }

    async fn get_session_owner(&self, session_id: &str) -> Result<Option<SessionOwner>, RagoError> {
        let row_opt =
            sqlx::query("SELECT tenant_id, subject_id FROM sessions WHERE session_id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("failed loading session owner: {e}")))?;
        if let Some(row) = row_opt {
            return Ok(Some(SessionOwner {
                tenant_id: row
                    .try_get("tenant_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                subject_id: row
                    .try_get("subject_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
            }));
        }
        let msg_row = sqlx::query(
            "SELECT tenant_id, subject_id FROM messages WHERE session_id = ? ORDER BY id ASC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading message owner: {e}")))?;
        if let Some(row) = msg_row {
            return Ok(Some(SessionOwner {
                tenant_id: row
                    .try_get("tenant_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                subject_id: row
                    .try_get("subject_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
            }));
        }
        Ok(None)
    }

    async fn list_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = sqlx::query(
            "SELECT role, content_json, created_at FROM (
                 SELECT id, role, content_json, created_at
                 FROM messages
                 WHERE session_id = ?
                 ORDER BY id DESC
                 LIMIT ?
             ) ORDER BY id ASC",
        )
        .bind(session_id)
        .bind(limit_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing messages: {e}")))?;

        rows.iter().map(row_to_message).collect()
    }

    async fn list_messages_scoped(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = if let Some(sub) = subject_id {
            sqlx::query(
                "SELECT role, content_json, created_at FROM (
                     SELECT id, role, content_json, created_at
                     FROM messages
                     WHERE session_id = ? AND tenant_id = ? AND subject_id = ?
                     ORDER BY id DESC
                     LIMIT ?
                 ) ORDER BY id ASC",
            )
            .bind(session_id)
            .bind(tenant_id)
            .bind(sub)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed listing scoped messages: {e}")))?
        } else {
            sqlx::query(
                "SELECT role, content_json, created_at FROM (
                     SELECT id, role, content_json, created_at
                     FROM messages
                     WHERE session_id = ? AND tenant_id = ? AND subject_id IS NULL
                     ORDER BY id DESC
                     LIMIT ?
                 ) ORDER BY id ASC",
            )
            .bind(session_id)
            .bind(tenant_id)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed listing scoped messages: {e}")))?
        };

        rows.iter().map(row_to_message).collect()
    }

    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError> {
        self.save_checkpoint_with_subject(cp, cp.subject_id.as_deref())
            .await
    }

    async fn load_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        let row_opt = sqlx::query(
            "SELECT checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at
             FROM run_checkpoints
             WHERE checkpoint_id = ?",
        )
        .bind(checkpoint_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading checkpoint: {e}")))?;

        let Some(row) = row_opt else {
            return Ok(None);
        };
        row_to_checkpoint(&row).map(Some)
    }

    async fn take_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        let row_opt = sqlx::query(
            "DELETE FROM run_checkpoints
             WHERE checkpoint_id = ?
             RETURNING checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at",
        )
        .bind(checkpoint_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed taking checkpoint: {e}")))?;

        let Some(row) = row_opt else {
            return Ok(None);
        };
        row_to_checkpoint(&row).map(Some)
    }

    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError> {
        let details_json = serde_json::to_string(&event.details)?;
        sqlx::query(
            "INSERT INTO audit_logs (event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&event.event_id)
        .bind(event.timestamp.to_rfc3339())
        .bind(&event.tenant_id)
        .bind(&event.run_id)
        .bind(&event.actor)
        .bind(&event.action)
        .bind(&event.outcome)
        .bind(details_json)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed inserting audit record: {e}")))?;
        Ok(())
    }

    async fn upsert_run(&self, record: &RunRecord) -> Result<(), RagoError> {
        let tools_json = serde_json::to_string(&record.tools_used)?;
        sqlx::query(
            "INSERT INTO runs
             (run_id, session_id, tenant_id, subject_id, agent_id, status, created_at, updated_at,
              model_id, prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
              tools_used_json, finish_reason, error_message)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(run_id) DO UPDATE SET
               status = excluded.status,
               updated_at = excluded.updated_at,
               model_id = CASE WHEN excluded.model_id != '' THEN excluded.model_id ELSE runs.model_id END,
               prompt_tokens = excluded.prompt_tokens,
               completion_tokens = excluded.completion_tokens,
               total_tokens = excluded.total_tokens,
               cost_usd = excluded.cost_usd,
               duration_ms = excluded.duration_ms,
               tools_used_json = excluded.tools_used_json,
               finish_reason = COALESCE(excluded.finish_reason, runs.finish_reason),
               error_message = excluded.error_message",
        )
        .bind(&record.run_id)
        .bind(&record.session_id)
        .bind(&record.tenant_id)
        .bind(&record.subject_id)
        .bind(&record.agent_id)
        .bind(&record.status)
        .bind(record.created_at.to_rfc3339())
        .bind(record.updated_at.to_rfc3339())
        .bind(&record.model_id)
        .bind(i64::try_from(record.usage.prompt_tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(record.usage.completion_tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(record.usage.total_tokens).unwrap_or(i64::MAX))
        .bind(record.cost_usd)
        .bind(i64::try_from(record.duration_ms).unwrap_or(i64::MAX))
        .bind(tools_json)
        .bind(&record.finish_reason)
        .bind(&record.error_message)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed upserting run record: {e}")))?;
        Ok(())
    }

    async fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, RagoError> {
        let row_opt = sqlx::query(
            "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                    prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                    tools_used_json, finish_reason, error_message, created_at, updated_at
             FROM runs WHERE run_id = ?",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading run record: {e}")))?;
        match row_opt {
            Some(row) => row_to_run_record(&row).map(Some),
            None => Ok(None),
        }
    }

    async fn list_runs(
        &self,
        tenant_id: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRecord>, RagoError> {
        let query = RunQuery {
            session_id: session_id.map(ToOwned::to_owned),
            limit,
            ..RunQuery::default()
        };
        self.query_runs(tenant_id, &query).await
    }

    async fn query_runs(
        &self,
        tenant_id: &str,
        query: &RunQuery,
    ) -> Result<Vec<RunRecord>, RagoError> {
        let rows = sqlx::query(
            "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                    prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                    tools_used_json, finish_reason, error_message, created_at, updated_at
             FROM runs
             WHERE tenant_id = ?1
               AND (?2 IS NULL OR session_id = ?2)
               AND (?3 IS NULL OR agent_id = ?3)
               AND (?4 IS NULL OR status = ?4)
               AND (?5 IS NULL OR subject_id = ?5 OR (?6 AND subject_id IS NULL))
               AND (?7 IS NULL OR created_at >= ?7)
               AND (?8 IS NULL OR created_at < ?8)
             ORDER BY created_at DESC, run_id
             LIMIT ?9 OFFSET ?10",
        )
        .bind(tenant_id)
        .bind(&query.session_id)
        .bind(&query.agent_id)
        .bind(&query.status)
        .bind(&query.subject_id)
        .bind(query.include_unowned)
        .bind(query.created_from.map(|t| t.to_rfc3339()))
        .bind(query.created_to.map(|t| t.to_rfc3339()))
        .bind(i64::try_from(query.limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(query.offset).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing runs: {e}")))?;
        rows.iter().map(row_to_run_record).collect()
    }

    async fn save_memory(&self, record: &MemoryRecord) -> Result<(), RagoError> {
        SqliteStore::save_memory(self, record).await
    }

    async fn list_memories(
        &self,
        tenant_id: &str,
        subject_id: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, RagoError> {
        let all = SqliteStore::list_memories(self, tenant_id, subject_id).await?;
        let skip = all.len().saturating_sub(limit);
        Ok(all.into_iter().skip(skip).collect())
    }

    async fn erase_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<ErasureReport, RagoError> {
        // S38: all or nothing, so a failure never reports data as erased while some of it is left.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RagoError::Storage(format!("failed starting erasure: {e}")))?;
        let msg_res = sqlx::query("DELETE FROM messages WHERE tenant_id = ? AND subject_id = ?")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing messages: {e}")))?;

        let cp_res =
            sqlx::query("DELETE FROM run_checkpoints WHERE tenant_id = ? AND subject_id = ?")
                .bind(tenant_id)
                .bind(subject_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| RagoError::Storage(format!("failed erasing checkpoints: {e}")))?;

        let mem_res = sqlx::query("DELETE FROM memories WHERE tenant_id = ? AND subject_id = ?")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing memories: {e}")))?;

        sqlx::query("DELETE FROM runs WHERE tenant_id = ? AND subject_id = ?")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing runs: {e}")))?;

        sqlx::query("DELETE FROM sessions WHERE tenant_id = ? AND subject_id = ?")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing sessions: {e}")))?;

        sqlx::query("DELETE FROM session_vaults WHERE tenant_id = ? AND subject_key = ?")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing session vaults: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| RagoError::Storage(format!("failed committing erasure: {e}")))?;

        Ok(ErasureReport {
            tenant_id: tenant_id.to_string(),
            subject_id: subject_id.to_string(),
            messages_deleted: msg_res.rows_affected(),
            checkpoints_deleted: cp_res.rows_affected(),
            memories_deleted: mem_res.rows_affected(),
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
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO session_vaults (tenant_id, session_id, subject_key, encrypted_blob, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(tenant_id, session_id, subject_key) DO UPDATE SET
               encrypted_blob = excluded.encrypted_blob,
               updated_at = excluded.updated_at",
        )
        .bind(tenant_id)
        .bind(session_id)
        .bind(subject_id.unwrap_or_default())
        .bind(encrypted_blob)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving sqlite session vault: {e}")))?;
        Ok(())
    }

    async fn load_session_vault(
        &self,
        tenant_id: &str,
        session_id: &str,
        subject_id: Option<&str>,
    ) -> Result<Option<Vec<u8>>, RagoError> {
        let row = sqlx::query(
            "SELECT encrypted_blob FROM session_vaults
             WHERE tenant_id = ? AND session_id = ? AND subject_key = ?",
        )
        .bind(tenant_id)
        .bind(session_id)
        .bind(subject_id.unwrap_or_default())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading sqlite session vault: {e}")))?;
        match row {
            Some(r) => {
                let blob: Vec<u8> = r
                    .try_get("encrypted_blob")
                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                Ok(Some(blob))
            }
            None => Ok(None),
        }
    }
}

fn time_column(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<DateTime<Utc>, RagoError> {
    let raw: String = row
        .try_get(column)
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    Ok(DateTime::parse_from_rfc3339(&raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now()))
}

fn row_to_message(row: &sqlx::sqlite::SqliteRow) -> Result<Message, RagoError> {
    let failed = |e: sqlx::Error| RagoError::Storage(e.to_string());
    let role: String = row.try_get("role").map_err(failed)?;
    let content: String = row.try_get("content_json").map_err(failed)?;
    Ok(Message {
        role: str_to_role(&role),
        content: serde_json::from_str(&content)?,
        timestamp: time_column(row, "created_at")?,
    })
}

fn row_to_run_record(row: &sqlx::sqlite::SqliteRow) -> Result<RunRecord, RagoError> {
    let created_str: String = row
        .try_get("created_at")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let updated_str: String = row
        .try_get("updated_at")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let tools_str: String = row
        .try_get("tools_used_json")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let prompt_tokens: i64 = row
        .try_get("prompt_tokens")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let completion_tokens: i64 = row
        .try_get("completion_tokens")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let total_tokens: i64 = row
        .try_get("total_tokens")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let duration_ms: i64 = row
        .try_get("duration_ms")
        .map_err(|e| RagoError::Storage(e.to_string()))?;

    let created_at = DateTime::parse_from_rfc3339(&created_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let updated_at = DateTime::parse_from_rfc3339(&updated_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    Ok(RunRecord {
        run_id: row
            .try_get("run_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        session_id: row
            .try_get("session_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        tenant_id: row
            .try_get("tenant_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        subject_id: row
            .try_get("subject_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        agent_id: row
            .try_get("agent_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        model_id: row
            .try_get("model_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        status: row
            .try_get("status")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        usage: TokenUsage {
            prompt_tokens: u64::try_from(prompt_tokens).unwrap_or(0),
            completion_tokens: u64::try_from(completion_tokens).unwrap_or(0),
            total_tokens: u64::try_from(total_tokens).unwrap_or(0),
        },
        cost_usd: row
            .try_get("cost_usd")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        duration_ms: u64::try_from(duration_ms).unwrap_or(0),
        tools_used: serde_json::from_str(&tools_str).unwrap_or_default(),
        finish_reason: row
            .try_get("finish_reason")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        error_message: row
            .try_get("error_message")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        created_at,
        updated_at,
    })
}

fn row_to_checkpoint(row: &sqlx::sqlite::SqliteRow) -> Result<RunCheckpoint, RagoError> {
    let state_str: String = row
        .try_get("state_json")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let taint_int: i64 = row
        .try_get("taint")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let class_int: i64 = row
        .try_get("data_classification")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let created_str: String = row
        .try_get("created_at")
        .map_err(|e| RagoError::Storage(e.to_string()))?;

    let created_at = DateTime::parse_from_rfc3339(&created_str)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    let class_u8 = u8::try_from(class_int).unwrap_or(1);
    let data_classification =
        DataClassification::try_from(class_u8).unwrap_or(DataClassification::Level1Public);

    Ok(RunCheckpoint {
        checkpoint_id: row
            .try_get("checkpoint_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        run_id: row
            .try_get("run_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        session_id: row
            .try_get("session_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        tenant_id: row
            .try_get("tenant_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        subject_id: row
            .try_get("subject_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        agent_id: row
            .try_get("agent_id")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        state_json: serde_json::from_str(&state_str)?,
        taint: int_to_taint(taint_int),
        data_classification,
        created_at,
    })
}

fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn str_to_role(s: &str) -> Role {
    match s {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    }
}

fn taint_to_int(taint: TaintLevel) -> i64 {
    match taint {
        TaintLevel::Trusted => 0,
        TaintLevel::External => 1,
        TaintLevel::Untrusted => 2,
    }
}

fn int_to_taint(v: i64) -> TaintLevel {
    match v {
        1 => TaintLevel::External,
        2 => TaintLevel::Untrusted,
        _ => TaintLevel::Trusted,
    }
}
