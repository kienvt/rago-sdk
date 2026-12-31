use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rago_core::{
    AuditRecord, DataClassification, ErasureReport, MemoryRecord, Message, RagoError, Role,
    RunCheckpoint, RunQuery, RunRecord, SessionOwner, SessionSummary, Storage, TaintLevel,
    TokenUsage,
};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{AssertSqlSafe, Row};
use tokio::sync::OnceCell;

use crate::memory::MemoryEntry;

/// Embedded PostgreSQL migration SQL for schema inspection and verification.
pub const POSTGRES_INIT_SQL: &str = include_str!("../migrations/postgres/0001_init.sql");

/// Production multi-tenant PostgreSQL storage backend (`sqlx`) with automatic migrations
/// covering sessions/messages, runs/checkpoints, memories, and tamper-ready `audit_logs`.
#[derive(Debug, Clone)]
pub struct PostgresStore {
    pool: PgPool,
    schema: Arc<OnceCell<Option<String>>>,
}

/// Schema created when none is configured.
const DEFAULT_SCHEMA: &str = "rago";
/// Advisory lock key ("rago" in ASCII).
const MIGRATION_LOCK: i64 = 0x7261_676f;
/// Every statement is idempotent, so databases migrated by v0.4.0 or earlier pass through safely.
const MIGRATIONS: &[(i32, &str)] = &[
    (1, POSTGRES_INIT_SQL),
    (
        2,
        include_str!("../migrations/postgres/0002_runs_metrics.sql"),
    ),
    (
        3,
        include_str!("../migrations/postgres/0003_session_vaults.sql"),
    ),
    (
        4,
        include_str!("../migrations/postgres/0004_message_run_id.sql"),
    ),
];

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

        let store = Self::from_pool(pool);
        store.migrate().await?;
        Ok(store)
    }

    /// Creates a `PostgresStore` from an existing `PgPool`, which may be shared with the host
    /// application. Call [`Self::migrate`] once before use.
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            schema: Arc::new(OnceCell::new()),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Keeps all tables in the given schema. Without this, an empty or shared database gets a
    /// schema named `rago`, while databases set up by v0.4.0 or earlier keep using the tables they
    /// already have (#146).
    pub fn with_schema(mut self, schema: &str) -> Result<Self, RagoError> {
        let valid = !schema.is_empty()
            && schema.len() <= 63
            && !schema.starts_with(|c: char| c.is_ascii_digit())
            && schema
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !valid {
            return Err(RagoError::InvalidSpec(
                "postgres schema must contain only a-z, 0-9 and '_' and not start with a digit"
                    .to_string(),
            ));
        }
        self.schema = Arc::new(OnceCell::new_with(Some(Some(schema.to_string()))));
        Ok(self)
    }

    /// Schema holding the tables, or `None` for the connection's default schema.
    async fn schema(&self) -> Result<Option<&str>, RagoError> {
        self.schema
            .get_or_try_init(|| async {
                let (own, legacy): (bool, bool) = sqlx::query_as(
                    "SELECT to_regclass('rago.run_checkpoints') IS NOT NULL,
                            to_regclass('run_checkpoints') IS NOT NULL
                                AND to_regclass('memories') IS NOT NULL
                                AND to_regclass('audit_logs') IS NOT NULL",
                )
                .fetch_one(&self.pool)
                .await
                .map_err(|e| {
                    RagoError::Storage(format!("failed inspecting postgres schema: {e}"))
                })?;
                Ok((own || !legacy).then(|| DEFAULT_SCHEMA.to_string()))
            })
            .await
            .map(Option::as_deref)
    }

    /// Resolves `{s}` in a statement to the schema prefix.
    async fn sql(&self, statement: &'static str) -> Result<AssertSqlSafe<String>, RagoError> {
        let prefix = match self.schema().await? {
            Some(schema) => format!("\"{schema}\"."),
            None => String::new(),
        };
        Ok(AssertSqlSafe(statement.replace("{s}", &prefix)))
    }

    /// Creates or upgrades the tables. Applied versions are recorded in `rago_migrations`, never in
    /// `_sqlx_migrations`, which may belong to the host application.
    pub async fn migrate(&self) -> Result<(), RagoError> {
        let failed = |e: sqlx::Error| RagoError::Storage(format!("postgres migration failed: {e}"));
        let schema = self.schema().await?;
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // Several instances may start at once.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        if let Some(schema) = schema {
            // `CREATE SCHEMA IF NOT EXISTS` needs the CREATE privilege even when it exists.
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                    .bind(schema)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(failed)?;
            if !exists {
                sqlx::raw_sql(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
                    .execute(&mut *tx)
                    .await
                    .map_err(failed)?;
            }
            sqlx::raw_sql(AssertSqlSafe(format!(
                "SET LOCAL search_path TO \"{schema}\""
            )))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        }
        sqlx::raw_sql(
            "CREATE TABLE IF NOT EXISTS rago_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        for (version, statements) in MIGRATIONS {
            let applied = sqlx::query(
                "INSERT INTO rago_migrations (version) VALUES ($1) ON CONFLICT DO NOTHING",
            )
            .bind(version)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
            if applied.rows_affected() > 0 {
                sqlx::raw_sql(*statements)
                    .execute(&mut *tx)
                    .await
                    .map_err(failed)?;
            }
        }
        tx.commit().await.map_err(failed)
    }

    pub async fn append_message_with_subject(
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
        let content_json = serde_json::to_value(&msg.content)?;
        let level = i16::from(u8::from(data_classification));

        sqlx::query(self.sql("INSERT INTO {s}sessions (session_id, tenant_id, subject_id, data_classification, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (session_id) DO UPDATE SET
               data_classification = GREATEST(sessions.data_classification, EXCLUDED.data_classification)").await?)
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(level)
        .bind(msg.timestamp)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed upserting postgres session: {e}")))?;

        sqlx::query(self.sql("INSERT INTO {s}messages (session_id, tenant_id, subject_id, role, content_json, created_at, run_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)").await?)
        .bind(session_id)
        .bind(tenant_id)
        .bind(subject_id)
        .bind(role)
        .bind(content_json)
        .bind(msg.timestamp)
        .bind(run_id)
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
        sqlx::query(self.sql("INSERT INTO {s}run_checkpoints
             (checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (checkpoint_id) DO UPDATE SET
               subject_id = COALESCE(EXCLUDED.subject_id, run_checkpoints.subject_id),
               state_json = EXCLUDED.state_json,
               taint = EXCLUDED.taint,
               data_classification = EXCLUDED.data_classification").await?)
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
        let res = sqlx::query(
            self.sql("DELETE FROM {s}run_checkpoints WHERE checkpoint_id = $1")
                .await?,
        )
        .bind(checkpoint_id)
        .execute(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed deleting postgres checkpoint: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn save_memory(&self, entry: &MemoryEntry) -> Result<(), RagoError> {
        sqlx::query(self.sql("INSERT INTO {s}memories (memory_id, tenant_id, subject_id, agent_id, key, value_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (memory_id) DO UPDATE SET value_json = EXCLUDED.value_json").await?)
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
            self.sql(
                "SELECT memory_id, tenant_id, subject_id, agent_id, key, value_json, created_at
             FROM {s}memories
             WHERE tenant_id = $1 AND subject_id = $2
             ORDER BY created_at ASC",
            )
            .await?,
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
        sqlx::query(self.sql("INSERT INTO {s}audit_logs
             (event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json, prev_hash, entry_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)").await?)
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
        let rows = sqlx::query(self.sql("SELECT event_id, timestamp, tenant_id, run_id, actor, action, outcome, details_json
             FROM {s}audit_logs
             WHERE tenant_id = $1
             ORDER BY seq_no ASC").await?)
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
        let rows = sqlx::query(self.sql("SELECT role, content_json, created_at FROM {s}messages WHERE tenant_id = $1 AND run_id = $2 ORDER BY id ASC").await?)
            .bind(tenant_id)
            .bind(run_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("failed listing postgres run messages: {e}")))?;
        rows.iter().map(row_to_message).collect()
    }

    async fn list_sessions(
        &self,
        tenant_id: &str,
        subject_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<SessionSummary>, RagoError> {
        let failed =
            |e: sqlx::Error| RagoError::Storage(format!("failed listing postgres sessions: {e}"));
        let rows = sqlx::query(
            self.sql(
                "SELECT s.session_id, s.tenant_id, s.subject_id, s.created_at,
                    COUNT(m.id) AS message_count,
                    COALESCE(MAX(m.created_at), s.created_at) AS last_activity_at
             FROM {s}sessions s
             LEFT JOIN {s}messages m ON m.session_id = s.session_id AND m.tenant_id = s.tenant_id
             WHERE s.tenant_id = $1 AND ($2::text IS NULL OR s.subject_id = $2)
             GROUP BY s.session_id, s.tenant_id, s.subject_id, s.created_at
             ORDER BY last_activity_at DESC, s.session_id
             LIMIT $3 OFFSET $4",
            )
            .await?,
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
                    created_at: row.try_get("created_at").map_err(failed)?,
                    last_activity_at: row.try_get("last_activity_at").map_err(failed)?,
                })
            })
            .collect()
    }

    async fn delete_session(&self, tenant_id: &str, session_id: &str) -> Result<bool, RagoError> {
        let failed =
            |e: sqlx::Error| RagoError::Storage(format!("failed deleting postgres session: {e}"));
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let mut deleted = 0;
        deleted += sqlx::query(
            self.sql("DELETE FROM {s}messages WHERE tenant_id = $1 AND session_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?
        .rows_affected();
        deleted += sqlx::query(
            self.sql("DELETE FROM {s}run_checkpoints WHERE tenant_id = $1 AND session_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?
        .rows_affected();
        deleted += sqlx::query(
            self.sql("DELETE FROM {s}runs WHERE tenant_id = $1 AND session_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?
        .rows_affected();
        deleted += sqlx::query(
            self.sql("DELETE FROM {s}session_vaults WHERE tenant_id = $1 AND session_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?
        .rows_affected();
        deleted += sqlx::query(
            self.sql("DELETE FROM {s}sessions WHERE tenant_id = $1 AND session_id = $2")
                .await?,
        )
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
            self.sql(
                "SELECT s.tenant_id, s.session_id FROM {s}sessions s
             WHERE ($1::text IS NULL OR s.tenant_id = $1)
               AND s.created_at < $2
               AND NOT EXISTS (SELECT 1 FROM {s}messages m
                               WHERE m.session_id = s.session_id AND m.created_at >= $2)
               AND NOT EXISTS (SELECT 1 FROM {s}runs r
                               WHERE r.tenant_id = s.tenant_id AND r.session_id = s.session_id
                                 AND r.updated_at >= $2)",
            )
            .await?,
        )
        .bind(tenant_id)
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RagoError::Storage(format!("failed listing inactive postgres sessions: {e}"))
        })?;
        let mut deleted = 0;
        for (tenant_id, session_id) in rows {
            deleted += u64::from(Storage::delete_session(self, &tenant_id, &session_id).await?);
        }
        Ok(deleted)
    }

    async fn get_session_owner(&self, session_id: &str) -> Result<Option<SessionOwner>, RagoError> {
        let row_opt = sqlx::query(
            self.sql("SELECT tenant_id, subject_id FROM {s}sessions WHERE session_id = $1")
                .await?,
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed loading postgres session owner: {e}")))?;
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
        let msg_row = sqlx::query(self.sql("SELECT tenant_id, subject_id FROM {s}messages WHERE session_id = $1 ORDER BY id ASC LIMIT 1").await?)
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
            self.sql(
                "SELECT role, content_json, created_at FROM (
                 SELECT id, role, content_json, created_at
                 FROM {s}messages
                 WHERE session_id = $1
                 ORDER BY id DESC
                 LIMIT $2
             ) sub ORDER BY id ASC",
            )
            .await?,
        )
        .bind(session_id)
        .bind(limit_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RagoError::Storage(format!("failed listing postgres messages: {e}")))?;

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
                self.sql(
                    "SELECT role, content_json, created_at FROM (
                     SELECT id, role, content_json, created_at
                     FROM {s}messages
                     WHERE session_id = $1 AND tenant_id = $2 AND subject_id = $3
                     ORDER BY id DESC
                     LIMIT $4
                 ) sub ORDER BY id ASC",
                )
                .await?,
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
                self.sql(
                    "SELECT role, content_json, created_at FROM (
                     SELECT id, role, content_json, created_at
                     FROM {s}messages
                     WHERE session_id = $1 AND tenant_id = $2 AND subject_id IS NULL
                     ORDER BY id DESC
                     LIMIT $3
                 ) sub ORDER BY id ASC",
                )
                .await?,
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
        let row_opt = sqlx::query(self.sql("SELECT checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at
             FROM {s}run_checkpoints
             WHERE checkpoint_id = $1").await?)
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
        let row_opt = sqlx::query(self.sql("DELETE FROM {s}run_checkpoints
             WHERE checkpoint_id = $1
             RETURNING checkpoint_id, run_id, session_id, tenant_id, subject_id, agent_id, state_json, taint, data_classification, created_at").await?)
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
        sqlx::query(self.sql("INSERT INTO {s}runs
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
               error_message = EXCLUDED.error_message").await?)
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
            self.sql(
                "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                    prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                    tools_used_json, finish_reason, error_message, created_at, updated_at
             FROM {s}runs WHERE run_id = $1",
            )
            .await?,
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
            self.sql(
                "SELECT run_id, session_id, tenant_id, subject_id, agent_id, model_id, status,
                    prompt_tokens, completion_tokens, total_tokens, cost_usd, duration_ms,
                    tools_used_json, finish_reason, error_message, created_at, updated_at
             FROM {s}runs
             WHERE tenant_id = $1
               AND ($2::text IS NULL OR session_id = $2)
               AND ($3::text IS NULL OR agent_id = $3)
               AND ($4::text IS NULL OR status = $4)
               AND ($5::text IS NULL OR subject_id = $5 OR ($6 AND subject_id IS NULL))
               AND ($7::timestamptz IS NULL OR created_at >= $7)
               AND ($8::timestamptz IS NULL OR created_at < $8)
             ORDER BY created_at DESC, run_id
             LIMIT $9 OFFSET $10",
            )
            .await?,
        )
        .bind(tenant_id)
        .bind(&query.session_id)
        .bind(&query.agent_id)
        .bind(&query.status)
        .bind(&query.subject_id)
        .bind(query.include_unowned)
        .bind(query.created_from)
        .bind(query.created_to)
        .bind(i64::try_from(query.limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(query.offset).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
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

        let msg_res = sqlx::query(
            self.sql("DELETE FROM {s}messages WHERE tenant_id = $1 AND subject_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres messages: {e}")))?;

        let cp_res = sqlx::query(
            self.sql("DELETE FROM {s}run_checkpoints WHERE tenant_id = $1 AND subject_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres checkpoints: {e}")))?;

        let mem_res = sqlx::query(
            self.sql("DELETE FROM {s}memories WHERE tenant_id = $1 AND subject_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres memories: {e}")))?;

        // S32: Propagate ALL delete errors inside the PostgreSQL transaction — swallowing an error
        // leaves the tx in aborted state so `commit()` rolls back while falsely reporting success!
        sqlx::query(
            self.sql("DELETE FROM {s}runs WHERE tenant_id = $1 AND subject_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres runs: {e}")))?;

        sqlx::query(
            self.sql("DELETE FROM {s}sessions WHERE tenant_id = $1 AND subject_id = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres sessions: {e}")))?;

        sqlx::query(
            self.sql("DELETE FROM {s}session_vaults WHERE tenant_id = $1 AND subject_key = $2")
                .await?,
        )
        .bind(tenant_id)
        .bind(subject_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| RagoError::Storage(format!("failed erasing postgres session vaults: {e}")))?;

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
        sqlx::query(self.sql("INSERT INTO {s}session_vaults (tenant_id, session_id, subject_key, encrypted_blob, updated_at)
             VALUES ($1, $2, $3, $4, NOW())
             ON CONFLICT (tenant_id, session_id, subject_key) DO UPDATE SET
               encrypted_blob = EXCLUDED.encrypted_blob,
               updated_at = NOW()").await?)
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
            self.sql(
                "SELECT encrypted_blob FROM {s}session_vaults
             WHERE tenant_id = $1 AND session_id = $2 AND subject_key = $3",
            )
            .await?,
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

fn row_to_message(row: &sqlx::postgres::PgRow) -> Result<Message, RagoError> {
    let failed = |e: sqlx::Error| RagoError::Storage(e.to_string());
    let role: String = row.try_get("role").map_err(failed)?;
    Ok(Message {
        role: str_to_role(&role),
        content: serde_json::from_value(row.try_get("content_json").map_err(failed)?)?,
        timestamp: row.try_get("created_at").map_err(failed)?,
    })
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
