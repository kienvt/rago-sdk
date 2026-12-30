use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::{
    AuditRecord, DataClassification, ErasureReport, MemoryRecord, Message, RagoError, Role,
    RunCheckpoint, RunRecord, SessionOwner, Storage, TaintLevel, TokenUsage,
};
use sqlx::Row;
use sqlx::postgres::{PgPool, PgPoolOptions};

use crate::memory::MemoryEntry;

/// Embedded PostgreSQL migration SQL for schema inspection and verification.
pub const POSTGRES_INIT_SQL: &str = include_str!("../migrations/postgres/0001_init.sql");

/// Production multi-tenant PostgreSQL storage backend (`sqlx`) with automatic migrations
/// covering sessions/messages, runs/checkpoints, memories, and tamper-ready `audit_logs`.
#[derive(Debug, Clone)]
pub struct PostgresStore {
    pool: PgPool,
}

impl PostgresStore {
    /// Connects to a PostgreSQL database URL and runs embedded PostgreSQL migrations.
    pub async fn connect(url: &str) -> Result<Self, RagoError> {
        Self::connect_with_max_connections(url, 16).await
    }

    pub async fn connect_with_max_connections(
        url: &str,
        max_connections: u32,
    ) -> Result<Self, RagoError> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections.max(1))
            .connect(url)
            .await
            .map_err(|e| RagoError::Storage(format!("failed connecting to postgres: {e}")))?;

        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    /// Creates a `PostgresStore` from an existing `PgPool` (useful for shared pools in `rago-server`).
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn migrate(&self) -> Result<(), RagoError> {
        sqlx::migrate!("./migrations/postgres")
            .run(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("postgres migration failed: {e}")))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS session_vaults (
                tenant_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                subject_key TEXT NOT NULL DEFAULT '',
                encrypted_blob BYTEA NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (tenant_id, session_id, subject_key)
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("postgres session_vaults init failed: {e}")))?;
        Ok(())
    }

    pub async fn append_message_with_subject(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        msg: &Message,
    ) -> Result<(), RagoError> {
        let role = role_to_str(msg.role);
        let content_json = serde_json::to_value(&msg.content)?;
        let level = i16::from(u8::from(data_classification));

        sqlx::query(
            "INSERT INTO sessions (session_id, tenant_id, subject_id, data_classification, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (session_id) DO UPDATE SET
               data_classification = GREATEST(sessions.data_classification, EXCLUDED.data_classification)",
        )
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(level)
        .bind(msg.timestamp)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed upserting postgres session: {e}")))?;

        sqlx::query(
            "INSERT INTO messages (session_id, tenant_id, subject_id, role, content_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(role)
        .bind(content_json)
        .bind(msg.timestamp)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed inserting postgres message: {e}")))?;

        Ok(())
    }

    pub async fn save_checkpoint_with_subject(
        &self,
        cp: &RunCheckpoint,
        subject_id: Option<&str>,
    ) -> Result<(), RagoError> {
        let taint = taint_to_i16(cp.taint);
        let classification = i16::from(u8::from(cp.data_classification));

        let eff_subject = subject_id.or(cp.subject_id.as_deref());
        sqlx::query(
            "INSERT INTO run_checkpoints
             (checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (checkpoint_id) DO UPDATE SET
               subject_id = COALESCE(EXCLUDED.subject_id, run_checkpoints.subject_id),
               state_json = EXCLUDED.state_json,
               taint = EXCLUDED.taint,
               data_classification = EXCLUDED.data_classification",
        )
        .bind(&cp.checkpoint_id)
        .bind(&cp.run_id)
        .bind(&cp.session_id)
        .bind(&cp.tenant_id)
        .bind(eff_subject)
        .bind(&cp.agent_id)
        .bind(&cp.state_json)
        .bind(taint)
        .bind(classification)
        .bind(cp.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving postgres checkpoint: {e}")))?;

        Ok(())
    }

    pub async fn delete_checkpoint(&self, checkpoint_id: &str) -> Result<bool, RagoError> {
        let res = sqlx::query("DELETE FROM run_checkpoints WHERE checkpoint_id = $1")
            .bind(checkpoint_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed deleting postgres checkpoint: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn save_memory(&self, entry: &MemoryEntry) -> Result<(), RagoError> {
        sqlx::query(
            "INSERT INTO memories (memory_id, tenant_id, subject_id, agent_id, key, value_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (memory_id) DO UPDATE SET value_json = EXCLUDED.value_json",
        )
        .bind(&entry.memory_id)
        .bind(&entry.tenant_id)
        .bind(&entry.subject_id)
        .bind(&entry.agent_id)
        .bind(&entry.key)
        .bind(&entry.value)
        .bind(entry.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving postgres memory: {e}")))?;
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
             WHERE tenant_id = $1 AND subject_id = $2
             ORDER BY created_at ASC",
        )
        .bind(tenant_id)
        .bind(subject_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing postgres memories: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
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
                value: row
                    .try_get("value_json")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
                created_at: row
                    .try_get("created_at")
                    .map_err(|e| RagoError::Storage(e.to_string()))?,
            });
        }
        Ok(out)
    }

    pub async fn append_chained_audit(
        &self,
        event: &AuditRecord,
        prev_hash: Option<&str>,
        entry_hash: Option<&str>,
    ) -> Result<(), RagoError> {
        let details_json = serde_json::to_value(&event.details)?;
        sqlx::query(
            "INSERT INTO audit_logs
             (event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json, prev_hash, entry_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&event.event_id)
        .bind(event.timestamp)
        .bind(&event.tenant_id)
        .bind(&event.run_id)
        .bind(&event.actor)
        .bind(&event.action)
        .bind(&event.outcome)
        .bind(details_json)
        .bind(prev_hash)
        .bind(entry_hash)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed inserting postgres audit record: {e}")))?;
        Ok(())
    }

    pub async fn list_audit_logs(&self, tenant_id: &str) -> Result<Vec<AuditRecord>, RagoError> {
        let rows = sqlx::query(
            "SELECT event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json
             FROM audit_logs
             WHERE tenant_id = $1
             ORDER BY seq_no ASC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing postgres audit logs: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let details_val: serde_json::Value = row
                .try_get("details_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let timestamp: DateTime<Utc> = row
                .try_get("timestamp")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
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
                details: serde_json::from_value(details_val)?,
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl Storage for PostgresStore {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError> {
        self.append_message_with_subject(
            session_id,
            "default",
            None,
            DataClassification::Level1Public,
            msg,
        )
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
        self.append_message_with_subject(
            session_id,
            tenant_id,
            subject_id,
            data_classification,
            msg,
        )
        .await
    }

    async fn get_session_owner(&self, session_id: &str) -> Result<Option<SessionOwner>, RagoError> {
        let row_opt =
            sqlx::query("SELECT tenant_id, subject_id FROM sessions WHERE session_id = $1")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| {
                    RagoError::Storage(format!("failed loading postgres session owner: {e}"))
                })?;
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
            "SELECT tenant_id, subject_id FROM messages WHERE session_id = $1 ORDER BY id ASC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading postgres message owner: {e}")))?;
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
                 WHERE session_id = $1
                 ORDER BY id DESC
                 LIMIT $2
             ) sub ORDER BY id ASC",
        )
        .bind(session_id)
        .bind(limit_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing postgres messages: {e}")))?;

        let mut msgs = Vec::with_capacity(rows.len());
        for row in rows {
            let role_str: String = row
                .try_get("role")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let content_val: serde_json::Value = row
                .try_get("content_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let timestamp: DateTime<Utc> = row
                .try_get("created_at")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            msgs.push(Message {
                role: str_to_role(&role_str),
                content: serde_json::from_value(content_val)?,
                timestamp,
            });
        }
        Ok(msgs)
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
                     WHERE session_id = $1 AND tenant_id = $2 AND subject_id = $3
                     ORDER BY id DESC
                     LIMIT $4
                 ) sub ORDER BY id ASC",
            )
            .bind(session_id)
            .bind(tenant_id)
            .bind(sub)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("failed listing scoped postgres messages: {e}"))
            })?
        } else {
            sqlx::query(
                "SELECT role, content_json, created_at FROM (
                     SELECT id, role, content_json, created_at
                     FROM messages
                     WHERE session_id = $1 AND tenant_id = $2 AND subject_id IS NULL
                     ORDER BY id DESC
                     LIMIT $3
                 ) sub ORDER BY id ASC",
            )
            .bind(session_id)
            .bind(tenant_id)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("failed listing scoped postgres messages: {e}"))
            })?
        };

        let mut msgs = Vec::with_capacity(rows.len());
        for row in rows {
            let role_str: String = row
                .try_get("role")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let content_val: serde_json::Value = row
                .try_get("content_json")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let timestamp: DateTime<Utc> = row
                .try_get("created_at")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            msgs.push(Message {
                role: str_to_role(&role_str),
                content: serde_json::from_value(content_val)?,
                timestamp,
            });
        }
        Ok(msgs)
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
             WHERE checkpoint_id = $1",
        )
        .bind(checkpoint_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading postgres checkpoint: {e}")))?;

        let Some(row) = row_opt else {
            return Ok(None);
        };
        pg_row_to_checkpoint(&row).map(Some)
    }

    async fn take_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        let row_opt = sqlx::query(
            "DELETE FROM run_checkpoints
             WHERE checkpoint_id = $1
             RETURNING checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at",
        )
        .bind(checkpoint_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed taking postgres checkpoint: {e}")))?;

        let Some(row) = row_opt else {
            return Ok(None);
        };
        pg_row_to_checkpoint(&row).map(Some)
    }

    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError> {
        self.append_chained_audit(event, None, None).await
    }

    async fn upsert_run(&self, record: &RunRecord) -> Result<(), RagoError> {
        let tools_val = serde_json::to_value(&record.tools_used)?;
        sqlx::query(
            "INSERT INTO runs
             (run_id, session_id, tenant_id, subject_id, agent_id, status, created_at, updated_at,
              model_id, prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
              tools_used_json, finish_reason, error_message)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
             ON CONFLICT (run_id) DO UPDATE SET
               status = EXCLUDED.status,
               updated_at = EXCLUDED.updated_at,
               model_id = CASE WHEN EXCLUDED.model_id <> '' THEN EXCLUDED.model_id ELSE runs.model_id END,
               prompt_tokens = EXCLUDED.prompt_tokens,
               completion_tokens = EXCLUDED.completion_tokens,
               total_tokens = EXCLUDED.total_tokens,
               cost_usd = EXCLUDED.cost_usd,
               duration_ms = EXCLUDED.duration_ms,
               tools_used_json = EXCLUDED.tools_used_json,
               finish_reason = COALESCE(EXCLUDED.finish_reason, runs.finish_reason),
               error_message = EXCLUDED.error_message",
        )
        .bind(&record.run_id)
        .bind(&record.session_id)
        .bind(&record.tenant_id)
        .bind(&record.subject_id)
        .bind(&record.agent_id)
        .bind(&record.status)
        .bind(record.created_at)
        .bind(record.updated_at)
        .bind(&record.model_id)
        .bind(i64::try_from(record.usage.prompt_tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(record.usage.completion_tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(record.usage.total_tokens).unwrap_or(i64::MAX))
        .bind(record.cost_usd)
        .bind(i64::try_from(record.duration_ms).unwrap_or(i64::MAX))
        .bind(tools_val)
        .bind(&record.finish_reason)
        .bind(&record.error_message)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed upserting postgres run record: {e}")))?;
        Ok(())
    }

    async fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>, RagoError> {
        let row_opt = sqlx::query(
            "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                    prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                    tools_used_json, finish_reason, error_message, created_at, updated_at
             FROM runs WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading postgres run record: {e}")))?;
        match row_opt {
            Some(row) => pg_row_to_run_record(&row).map(Some),
            None => Ok(None),
        }
    }

    async fn list_runs(
        &self,
        tenant_id: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunRecord>, RagoError> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = if let Some(sid) = session_id {
            sqlx::query(
                "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                        prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                        tools_used_json, finish_reason, error_message, created_at, updated_at
                 FROM runs
                 WHERE tenant_id = $1 AND session_id = $2
                 ORDER BY created_at DESC
                 LIMIT $3",
            )
            .bind(tenant_id)
            .bind(sid)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(
                "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                        prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                        tools_used_json, finish_reason, error_message, created_at, updated_at
                 FROM runs
                 WHERE tenant_id = $1
                 ORDER BY created_at DESC
                 LIMIT $2",
            )
            .bind(tenant_id)
            .bind(limit_i64)
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|e| RagoError::Storage(format!("failed listing postgres runs: {e}")))?;

        rows.iter().map(pg_row_to_run_record).collect()
    }

    async fn save_memory(&self, record: &MemoryRecord) -> Result<(), RagoError> {
        PostgresStore::save_memory(self, record).await
    }

    async fn list_memories(
        &self,
        tenant_id: &str,
        subject_id: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, RagoError> {
        let all = PostgresStore::list_memories(self, tenant_id, subject_id).await?;
        let skip = all.len().saturating_sub(limit);
        Ok(all.into_iter().skip(skip).collect())
    }

    async fn erase_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<ErasureReport, RagoError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RagoError::Storage(format!("failed starting erasure tx: {e}")))?;

        let msg_res = sqlx::query("DELETE FROM messages WHERE tenant_id = $1 AND subject_id = $2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing postgres messages: {e}")))?;

        let cp_res =
            sqlx::query("DELETE FROM run_checkpoints WHERE tenant_id = $1 AND subject_id = $2")
                .bind(tenant_id)
                .bind(subject_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    RagoError::Storage(format!("failed erasing postgres checkpoints: {e}"))
                })?;

        let mem_res = sqlx::query("DELETE FROM memories WHERE tenant_id = $1 AND subject_id = $2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing postgres memories: {e}")))?;

        // S32: Propagate ALL delete errors inside the PostgreSQL transaction — swallowing an error
        // leaves the tx in aborted state so `commit()` rolls back while falsely reporting success!
        sqlx::query("DELETE FROM runs WHERE tenant_id = $1 AND subject_id = $2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing postgres runs: {e}")))?;

        sqlx::query("DELETE FROM sessions WHERE tenant_id = $1 AND subject_id = $2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RagoError::Storage(format!("failed erasing postgres sessions: {e}")))?;

        sqlx::query("DELETE FROM session_vaults WHERE tenant_id = $1 AND subject_key = $2")
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("failed erasing postgres session vaults: {e}"))
            })?;

        tx.commit()
            .await
            .map_err(|e| RagoError::Storage(format!("failed committing erasure tx: {e}")))?;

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
        sqlx::query(
            "INSERT INTO session_vaults (tenant_id, session_id, subject_key, encrypted_blob, updated_at)
             VALUES ($1, $2, $3, $4, NOW())
             ON CONFLICT (tenant_id, session_id, subject_key) DO UPDATE SET
               encrypted_blob = EXCLUDED.encrypted_blob,
               updated_at = NOW()",
        )
        .bind(tenant_id)
        .bind(session_id)
        .bind(subject_id.unwrap_or_default())
        .bind(encrypted_blob)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed saving postgres session vault: {e}")))?;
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
             WHERE tenant_id = $1 AND session_id = $2 AND subject_key = $3",
        )
        .bind(tenant_id)
        .bind(session_id)
        .bind(subject_id.unwrap_or_default())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading postgres session vault: {e}")))?;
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

fn pg_row_to_run_record(row: &sqlx::postgres::PgRow) -> Result<RunRecord, RagoError> {
    let tools_val: serde_json::Value = row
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
        tools_used: serde_json::from_value(tools_val).unwrap_or_default(),
        finish_reason: row
            .try_get("finish_reason")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        error_message: row
            .try_get("error_message")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        created_at: row
            .try_get("created_at")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        updated_at: row
            .try_get("updated_at")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
    })
}

fn pg_row_to_checkpoint(row: &sqlx::postgres::PgRow) -> Result<RunCheckpoint, RagoError> {
    let taint_i16: i16 = row
        .try_get("taint")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let class_i16: i16 = row
        .try_get("data_classification")
        .map_err(|e| RagoError::Storage(e.to_string()))?;
    let class_u8 = u8::try_from(class_i16).unwrap_or(1);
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
        state_json: row
            .try_get("state_json")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
        taint: i16_to_taint(taint_i16),
        data_classification,
        created_at: row
            .try_get("created_at")
            .map_err(|e| RagoError::Storage(e.to_string()))?,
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

fn taint_to_i16(taint: TaintLevel) -> i16 {
    match taint {
        TaintLevel::Trusted => 0,
        TaintLevel::External => 1,
        TaintLevel::Untrusted => 2,
    }
}

fn i16_to_taint(v: i16) -> TaintLevel {
    match v {
        1 => TaintLevel::External,
        2 => TaintLevel::Untrusted,
        _ => TaintLevel::Trusted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_migration_defines_all_four_table_groups_and_hash_chain_columns() {
        for table in [
            "CREATE TABLE IF NOT EXISTS sessions",
            "CREATE TABLE IF NOT EXISTS messages",
            "CREATE TABLE IF NOT EXISTS runs",
            "CREATE TABLE IF NOT EXISTS run_checkpoints",
            "CREATE TABLE IF NOT EXISTS memories",
            "CREATE TABLE IF NOT EXISTS audit_logs",
        ] {
            assert!(
                POSTGRES_INIT_SQL.contains(table),
                "missing table DDL in postgres migration: {table}"
            );
        }
        assert!(POSTGRES_INIT_SQL.contains("prev_hash TEXT"));
        assert!(POSTGRES_INIT_SQL.contains("entry_hash TEXT"));
        assert!(POSTGRES_INIT_SQL.contains("data_classification SMALLINT"));
        assert!(POSTGRES_INIT_SQL.contains("idx_pg_messages_subject"));
        assert!(POSTGRES_INIT_SQL.contains("idx_pg_checkpoints_subject"));
        assert!(POSTGRES_INIT_SQL.contains("idx_pg_memories_subject"));
    }

    #[test]
    fn role_and_taint_conversions_roundtrip() {
        for role in [Role::System, Role::User, Role::Assistant, Role::Tool] {
            assert_eq!(str_to_role(role_to_str(role)), role);
        }
        for taint in [
            TaintLevel::Trusted,
            TaintLevel::External,
            TaintLevel::Untrusted,
        ] {
            assert_eq!(i16_to_taint(taint_to_i16(taint)), taint);
        }
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL instance via RAGO_TEST_POSTGRES_URL"]
    async fn live_postgres_roundtrip_and_erasure() {
        let Ok(url) = std::env::var("RAGO_TEST_POSTGRES_URL") else {
            return;
        };
        let store = PostgresStore::connect(&url).await.unwrap();
        let tenant = format!("t_{}", uuid::Uuid::new_v4());
        let subject = "subj_pg_1";
        let session = format!("sess_{}", uuid::Uuid::new_v4());

        store
            .append_message_with_subject(
                &session,
                &tenant,
                Some(subject),
                DataClassification::Level3Confidential,
                &Message::user("Xin chào PostgresStore"),
            )
            .await
            .unwrap();
        let msgs = store.list_messages(&session, 10).await.unwrap();
        assert_eq!(msgs.len(), 1);

        let report = store.erase_subject(&tenant, subject).await.unwrap();
        assert_eq!(report.messages_deleted, 1);
    }
}
