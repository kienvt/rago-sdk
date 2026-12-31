use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;
use tokio_util::sync::CancellationToken;

use crate::error::RagoError;
use crate::event::RunEvent;
use crate::types::{
    AuditRecord, DataClassification, ErasureReport, MemoryRecord, Message, ModelRequest,
    ModelResponse, ModelStreamChunk, RetrievedContext, RunCheckpoint, RunContext, RunInput,
    RunOutput, RunQuery, RunRecord, SessionOwner, SessionSummary, ToolCapability, ToolDefinition,
    ToolOutput,
};

/// Provider-agnostic LLM interface.
#[async_trait]
pub trait Model: Send + Sync {
    fn provider_id(&self) -> &str;
    fn model_id(&self) -> &str;

    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError>;

    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError>;
}

/// Provider-agnostic Embeddings interface.
#[async_trait]
pub trait EmbeddingModel: Send + Sync {
    fn provider_id(&self) -> &str;
    fn model_id(&self) -> &str;
    fn dimensions(&self) -> Option<usize>;

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError>;
}

/// Unified executable tool contract (manual or generated via `#[rago::tool]`).
#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;

    /// Whether this tool is authorized to receive unmasked PII arguments from `MaskVault`
    /// immediately before execution. Defaults to `false` (least privilege).
    fn allow_pii_unmask(&self) -> bool {
        false
    }

    /// Optional per-tool timeout override (#78):
    /// - `None` (default): inherit the `Agent`'s configured `tool_timeout`.
    /// - `Some(None)`: disable the per-tool timeout (for multi-turn orchestrating tools such as
    ///   `DelegateToMemberTool` whose child runs enforce their own budgets & timeouts).
    /// - `Some(Some(dur))`: enforce an explicit timeout for this tool.
    fn timeout_override(&self) -> Option<Option<std::time::Duration>> {
        None
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError>;

    /// Optional HITL continuation hook for delegating tools (such as `DelegateToMemberTool`)
    /// whose `execute` returned `Err(RagoError::ApprovalRequired { checkpoint_id })` (#59).
    async fn resume_approval(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
        _child_checkpoint_id: &str,
        _decision: &str,
        _feedback: Option<String>,
    ) -> Result<ToolOutput, RagoError> {
        Err(RagoError::InvalidSpec(format!(
            "tool '{}' does not support delegated HITL approval resume",
            self.definition().name
        )))
    }
}

/// Unified member contract implemented by both Single `Agent` and Nested `Team`.
#[async_trait]
pub trait Member: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn capabilities(&self) -> &[ToolCapability];

    async fn run(&self, ctx: RunContext, input: RunInput) -> Result<RunOutput, RagoError>;

    async fn run_stream(
        &self,
        ctx: RunContext,
        input: RunInput,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError>;

    /// Resumes a paused HITL checkpoint belonging to this member (`decision` is
    /// `"approve_once"`, `"approve_session"`, or `"deny"`). Enables Team, Swarm,
    /// and Workflow orchestrators to pause and resume child members transparently (#31).
    async fn resume_approval_stream(
        &self,
        _ctx: RunContext,
        _checkpoint_id: &str,
        _decision: &str,
        _feedback: Option<String>,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        Err(RagoError::InvalidSpec(format!(
            "member '{}' does not support HITL checkpoint resume",
            self.id()
        )))
    }
}

/// Pluggable RAG retriever invoked automatically before model generation, allowing external
/// retrieval APIs (or built-in `KnowledgeBase` / `KnowledgeEngine`) to supply grounded content
/// and source citations without writing custom `AgentMiddleware`.
/// Verifies that `ctx` is authorized to access or resume `cp` (S2, S21).
///
/// Checks:
/// 1. Optional `rago.expected_run_id` metadata binding.
/// 2. Strict tenant isolation (`cp.tenant_id == caller_tenant_id`).
/// 3. Subject isolation (`cp.subject_id == principal.subject_id` unless caller holds `admin` or `approver`).
pub fn verify_checkpoint_owner(cp: &RunCheckpoint, ctx: &RunContext) -> Result<(), RagoError> {
    if let Some(expected_run_id) = ctx
        .metadata
        .get("rago.expected_run_id")
        .and_then(|v| v.as_str())
        && cp.run_id != expected_run_id
    {
        return Err(RagoError::PolicyDenied(format!(
            "checkpoint '{}' does not belong to run '{expected_run_id}'",
            cp.checkpoint_id
        )));
    }

    if let Some(principal) = &ctx.principal {
        if cp.tenant_id != principal.tenant_id {
            return Err(RagoError::PolicyDenied(
                "cannot access checkpoint belonging to another tenant".to_string(),
            ));
        }
        if let Some(ref owner_sub) = cp.subject_id {
            let is_privileged = principal
                .roles
                .iter()
                .any(|r| r == "admin" || r == "approver");
            if owner_sub != &principal.subject_id && !is_privileged {
                return Err(RagoError::PolicyDenied(
                    "cannot access checkpoint belonging to another subject".to_string(),
                ));
            }
        }
    } else if !ctx.tenant_id.is_empty() && cp.tenant_id != ctx.tenant_id {
        return Err(RagoError::PolicyDenied(
            "cannot access checkpoint belonging to another tenant".to_string(),
        ));
    }

    Ok(())
}

/// Loads `checkpoint_id`, verifies ownership via `verify_checkpoint_owner` BEFORE consuming it,
/// and then atomically takes the checkpoint so an unauthorized caller can never destroy another
/// tenant's or subject's pending approval checkpoint (S2, S21).
pub async fn take_checkpoint_verified(
    storage: &dyn Storage,
    checkpoint_id: &str,
    ctx: &RunContext,
) -> Result<RunCheckpoint, RagoError> {
    let preview = storage
        .load_checkpoint(checkpoint_id)
        .await?
        .ok_or_else(|| RagoError::Storage(format!("checkpoint '{checkpoint_id}' not found")))?;
    verify_checkpoint_owner(&preview, ctx)?;
    storage
        .take_checkpoint(checkpoint_id)
        .await?
        .ok_or_else(|| {
            RagoError::Storage(format!(
                "checkpoint '{checkpoint_id}' was already consumed or not found"
            ))
        })
}

/// Loads `checkpoint_id` (without consuming) and verifies ownership via `verify_checkpoint_owner` (S21).
pub async fn load_checkpoint_verified(
    storage: &dyn Storage,
    checkpoint_id: &str,
    ctx: &RunContext,
) -> Result<RunCheckpoint, RagoError> {
    let cp = storage
        .load_checkpoint(checkpoint_id)
        .await?
        .ok_or_else(|| RagoError::Storage(format!("checkpoint '{checkpoint_id}' not found")))?;
    verify_checkpoint_owner(&cp, ctx)?;
    Ok(cp)
}

/// Read-only catalog of registered skills used by `AgentFactory` to validate `AgentSpec.skills`
/// and inject Progressive Disclosure skill indexes without coupling `rago-agent` to `rago-skills` (#67).
pub trait SkillCatalog: Send + Sync {
    /// Returns `true` if `name` matches an existing skill (either qualified `core:foo`/`ext:bar` or short name).
    fn has_skill(&self, name: &str) -> bool;

    /// Generates a compact Progressive Disclosure prompt section restricted strictly to `allowed_names`.
    fn prompt_summary_for(&self, allowed_names: &[String]) -> Option<String>;
}

#[async_trait]
pub trait KnowledgeRetriever: Send + Sync {
    async fn retrieve(
        &self,
        ctx: &RunContext,
        query: &str,
    ) -> Result<Vec<RetrievedContext>, RagoError>;
}

/// Durable storage contract for sessions, runs, checkpoints, memories, audit logs, and erasure.
fn session_management_unsupported() -> RagoError {
    RagoError::Storage("this storage backend does not support session management".to_string())
}

#[async_trait]
pub trait Storage: Send + Sync {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError>;

    /// Appends a message scoped to a specific `(tenant_id, subject_id, data_classification)`
    /// so multi-tenant ownership checks and Right-to-Erasure (`erase_subject`) operate accurately.
    async fn append_message_scoped(
        &self,
        session_id: &str,
        _tenant_id: &str,
        _subject_id: Option<&str>,
        _data_classification: DataClassification,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.append_message(session_id, msg).await
    }

    /// Same as `append_message_scoped`, but also records which run produced the message so that
    /// `list_run_messages` can return it (#132).
    #[allow(clippy::too_many_arguments)]
    async fn append_run_message(
        &self,
        session_id: &str,
        tenant_id: &str,
        subject_id: Option<&str>,
        data_classification: DataClassification,
        _run_id: &str,
        msg: &Message,
    ) -> Result<(), RagoError> {
        self.append_message_scoped(session_id, tenant_id, subject_id, data_classification, msg)
            .await
    }

    /// Messages one run added to its session, oldest first (#132). Runs recorded before the backend
    /// kept track of this return an empty list.
    async fn list_run_messages(
        &self,
        _tenant_id: &str,
        _run_id: &str,
    ) -> Result<Vec<Message>, RagoError> {
        Ok(Vec::new())
    }

    /// Lists stored conversations of a tenant, optionally of one subject, most recently active
    /// first (#147).
    async fn list_sessions(
        &self,
        _tenant_id: &str,
        _subject_id: Option<&str>,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<SessionSummary>, RagoError> {
        Err(session_management_unsupported())
    }

    /// Deletes one conversation: messages, runs, checkpoints and the PII vault. Long-term memories
    /// belong to the subject and stay (#147). Returns whether anything was deleted.
    async fn delete_session(&self, _tenant_id: &str, _session_id: &str) -> Result<bool, RagoError> {
        Err(session_management_unsupported())
    }

    /// Deletes every conversation without activity since `cutoff`, for one tenant or for all, and
    /// returns how many were deleted (#147).
    async fn delete_inactive_sessions(
        &self,
        _tenant_id: Option<&str>,
        _cutoff: DateTime<Utc>,
    ) -> Result<u64, RagoError> {
        Err(session_management_unsupported())
    }

    /// Returns the owning `(tenant_id, subject_id)` of an existing session, or `None` if unknown.
    async fn get_session_owner(
        &self,
        _session_id: &str,
    ) -> Result<Option<SessionOwner>, RagoError> {
        Ok(None)
    }

    async fn list_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError>;

    /// Lists up to `limit` most recent messages strictly scoped to `(session_id, tenant_id, subject_id)`
    /// so embedded SDK callers sharing a storage backend never cross-read histories on colliding
    /// `session_id` values (S30).
    async fn list_messages_scoped(
        &self,
        session_id: &str,
        _tenant_id: &str,
        _subject_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError> {
        self.list_messages(session_id, limit).await
    }
    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError>;
    async fn load_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError>;

    /// Atomically loads AND removes a checkpoint so each HITL checkpoint can only be consumed once,
    /// even under concurrent approval requests.
    async fn take_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError> {
        self.load_checkpoint(checkpoint_id).await
    }

    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError>;

    /// Persists or updates a `RunRecord` (status, model, token usage, cost, duration, tools, error).
    async fn upsert_run(&self, _record: &RunRecord) -> Result<(), RagoError> {
        Ok(())
    }

    /// Loads a single persisted `RunRecord` by `run_id`.
    async fn get_run(&self, _run_id: &str) -> Result<Option<RunRecord>, RagoError> {
        Ok(None)
    }

    /// Lists persisted `RunRecord`s scoped to `tenant_id` (and optionally `session_id`), newest first.
    async fn list_runs(
        &self,
        _tenant_id: &str,
        _session_id: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<RunRecord>, RagoError> {
        Ok(Vec::new())
    }

    /// Lists runs of a tenant that match `query`, newest first (#148).
    async fn query_runs(
        &self,
        tenant_id: &str,
        query: &RunQuery,
    ) -> Result<Vec<RunRecord>, RagoError> {
        let runs = self
            .list_runs(tenant_id, query.session_id.as_deref(), usize::MAX)
            .await?;
        Ok(runs
            .into_iter()
            .filter(|run| query.matches(run))
            .skip(query.offset)
            .take(query.limit)
            .collect())
    }

    async fn save_memory(&self, _record: &MemoryRecord) -> Result<(), RagoError> {
        Ok(())
    }
    async fn list_memories(
        &self,
        _tenant_id: &str,
        _subject_id: &str,
        _limit: usize,
    ) -> Result<Vec<MemoryRecord>, RagoError> {
        Ok(Vec::new())
    }
    async fn erase_subject(
        &self,
        tenant_id: &str,
        subject_id: &str,
    ) -> Result<ErasureReport, RagoError>;

    /// Persists an encrypted, authenticated `MaskVault` snapshot scoped to `(tenant_id, session_id, subject_id)`
    /// so PII placeholder numbering stays consistent across turns in the same session (#75).
    async fn save_session_vault(
        &self,
        _tenant_id: &str,
        _session_id: &str,
        _subject_id: Option<&str>,
        _encrypted_blob: &[u8],
    ) -> Result<(), RagoError> {
        Ok(())
    }

    /// Loads an encrypted `MaskVault` snapshot for `(tenant_id, session_id, subject_id)` (#75).
    async fn load_session_vault(
        &self,
        _tenant_id: &str,
        _session_id: &str,
        _subject_id: Option<&str>,
    ) -> Result<Option<Vec<u8>>, RagoError> {
        Ok(None)
    }
}
