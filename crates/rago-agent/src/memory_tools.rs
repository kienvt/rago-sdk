use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    MemoryRecord, RagoError, RunContext, Storage, TaintLevel, Tool, ToolCapability, ToolDefinition,
    ToolOutput,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

fn resolve_subject_id(ctx: &RunContext) -> String {
    ctx.principal
        .as_ref()
        .map(|p| p.subject_id.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ctx.session_id.clone())
}

#[derive(Deserialize, JsonSchema)]
struct SaveMemoryArgs {
    /// Short key or topic describing this memory (e.g., "preferred_language", "project_stack").
    key: String,
    /// Structured or textual value to remember for future sessions.
    value: serde_json::Value,
}

/// Built-in tool allowing an `Agent` to persist durable long-term memories scoped to
/// `(tenant_id, subject_id, agent_id)` via `rago_core::Storage`.
pub struct SaveMemoryTool {
    storage: Arc<dyn Storage>,
    agent_id: String,
}

impl SaveMemoryTool {
    pub fn new(storage: Arc<dyn Storage>, agent_id: impl Into<String>) -> Self {
        Self {
            storage,
            agent_id: agent_id.into(),
        }
    }
}

#[async_trait]
impl Tool for SaveMemoryTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(SaveMemoryArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "save_memory".to_string(),
            description:
                "Save a durable long-term memory fact or user preference for future conversations."
                    .to_string(),
            parameters_schema: schema,
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: SaveMemoryArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "save_memory".to_string(),
                reason: e.to_string(),
            })?;
        let key = parsed.key.trim();
        if key.is_empty() {
            return Err(RagoError::InvalidToolArgs {
                tool: "save_memory".to_string(),
                reason: "memory key must not be empty".to_string(),
            });
        }
        let subject_id = resolve_subject_id(ctx);
        let record = MemoryRecord::new(
            &ctx.tenant_id,
            subject_id,
            &self.agent_id,
            key,
            parsed.value,
        );
        let memory_id = record.memory_id.clone();
        self.storage.save_memory(&record).await?;
        Ok(ToolOutput::ok(
            json!({
                "status": "saved",
                "memory_id": memory_id,
                "key": key,
            })
            .to_string(),
        ))
    }
}

#[derive(Deserialize, JsonSchema)]
struct RecallMemoryArgs {
    /// Optional keyword filter matched case-insensitively against keys and values.
    query: Option<String>,
    /// Maximum number of memory records to return (default 10, max 50).
    limit: Option<usize>,
}

/// Built-in tool allowing an `Agent` to recall previously saved long-term memories
/// scoped to `(tenant_id, subject_id)`.
pub struct RecallMemoryTool {
    storage: Arc<dyn Storage>,
}

impl RecallMemoryTool {
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl Tool for RecallMemoryTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(RecallMemoryArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "recall_memory".to_string(),
            description: "Recall previously saved long-term memories for the current user/subject."
                .to_string(),
            parameters_schema: schema,
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: RecallMemoryArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "recall_memory".to_string(),
                reason: e.to_string(),
            })?;
        let subject_id = resolve_subject_id(ctx);
        let limit = parsed.limit.unwrap_or(10).clamp(1, 50);
        let mut records = self
            .storage
            .list_memories(&ctx.tenant_id, &subject_id, 200)
            .await?;

        if let Some(q) = parsed
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let needle = q.to_lowercase();
            records.retain(|r| {
                r.key.to_lowercase().contains(&needle)
                    || r.value.to_string().to_lowercase().contains(&needle)
            });
        }

        if records.len() > limit {
            let skip = records.len() - limit;
            records = records.into_iter().skip(skip).collect();
        }

        Ok(ToolOutput::ok(serde_json::to_string_pretty(&records)?))
    }
}

/// Convenience helper returning both `save_memory` and `recall_memory` tools backed by `storage`.
pub fn memory_tools(storage: Arc<dyn Storage>, agent_id: impl Into<String>) -> Vec<Arc<dyn Tool>> {
    let agent_id = agent_id.into();
    vec![
        Arc::new(SaveMemoryTool::new(Arc::clone(&storage), agent_id)),
        Arc::new(RecallMemoryTool::new(storage)),
    ]
}
