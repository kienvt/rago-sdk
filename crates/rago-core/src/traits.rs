use async_trait::async_trait;
use futures::stream::BoxStream;
use tokio_util::sync::CancellationToken;

use crate::error::RagoError;
use crate::event::RunEvent;
use crate::types::{
    AuditRecord, ErasureReport, MemoryRecord, Message, ModelRequest, ModelResponse,
    ModelStreamChunk, RunCheckpoint, RunContext, RunInput, RunOutput, ToolCapability,
    ToolDefinition, ToolOutput,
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

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError>;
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
}

/// Durable storage contract for sessions, checkpoints, memories, audit logs, and erasure.
#[async_trait]
pub trait Storage: Send + Sync {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError>;
    async fn list_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, RagoError>;
    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError>;
    async fn load_checkpoint(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<RunCheckpoint>, RagoError>;
    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError>;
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
}
