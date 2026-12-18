#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago SDK — Unified facade crate for Microkernel Core, Multi-Agent (`Team`, `Workflow`),
//! Provider, Guardian, Security, Storage, Knowledge (RAG), Harness, MCP, and Skills APIs.

pub use rago_agent as agent;
pub use rago_core as core;
#[cfg(any(
    feature = "enterprise-routing",
    feature = "enterprise-iam",
    feature = "enterprise-audit"
))]
pub use rago_enterprise as enterprise;
#[cfg(feature = "gateway-sdk")]
pub use rago_gateway_sdk as gateway_sdk;
#[cfg(any(
    feature = "gov-vn-compliance",
    feature = "gov-vn-data-sec",
    feature = "gov-vn-docs"
))]
pub use rago_gov_vn as gov_vn;
#[cfg(feature = "guardian")]
pub use rago_guardian as guardian;
#[cfg(feature = "harness")]
pub use rago_harness as harness;
#[cfg(feature = "knowledge")]
pub use rago_knowledge as knowledge;
pub use rago_macros::tool;
#[cfg(feature = "mcp")]
pub use rago_mcp as mcp;
pub use rago_provider as provider;
#[cfg(feature = "security")]
pub use rago_security as security;
#[cfg(feature = "server")]
pub use rago_server as server;
#[cfg(feature = "skills")]
pub use rago_skills as skills;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use rago_storage as storage;
#[cfg(feature = "team")]
pub use rago_team as team;
#[cfg(feature = "workflow")]
pub use rago_workflow as workflow;

pub use rago_agent::{Agent, AgentFactory, ContextCompactor, SlidingWindowCompactor, ToolRegistry};
pub use rago_core::{
    AgentSpec, AiRiskTier, AuditExporter, AuditRecord, BudgetSpec, ComplianceDirective,
    ComplianceHook, ComplianceIncident, ContentPart, DataClassification, EmbeddingModel,
    ErasureReport, GuardianSpec, HookRegistry, KnowledgeQuery, Member, Message, MetadataFilter,
    MockModel, Model, ModelRequest, ModelResponse, ModelRouterHook, ModelSpec, ModelStreamChunk,
    NoOpAuditExporter, NoOpComplianceHook, NoOpModelRouter, NoOpPiiDetector, NoOpRagFilter,
    PiiDetectorPlugin, PiiSpan, Principal, ProviderErrorCode, RagFilterHook, RagoError, Role,
    RouteDecision, RouteRequest, RunCheckpoint, RunContext, RunEvent, RunInput, RunOutput, Storage,
    StructuredOutputSpec, TaintLevel, TeamModeSpec, TeamSpec, TokenUsage, Tool, ToolCallRequest,
    ToolCapability, ToolDefinition, ToolOutput, WorkflowSpec,
};
#[cfg(feature = "gateway-sdk")]
pub use rago_gateway_sdk::{
    ApprovalPrompt, ChannelTarget, DeltaCoalescer, DeltaCoalescerConfig, GatewayError, GatewayHost,
    GatewayPlugin, GatewayPolicy, GatewayRuntime, IdempotencyCache, InboundApproval,
    InboundAttachment, InboundEvent, InboundMessage, InboundSink, OutboundDelta, SessionMapper,
    split_platform_message,
};
#[cfg(feature = "guardian")]
pub use rago_guardian::{GuardedSession, GuardianConfig, MaskVault, ScrubAction, UnmaskPolicy};
#[cfg(feature = "ml-guard")]
pub use rago_guardian::{MlClassifier, MlGuardConfig, MlInjectionGuard, OnnxInjectionClassifier};
#[cfg(feature = "harness")]
pub use rago_harness::{
    BashAstInspector, BubblewrapSandbox, DirectSandbox, HarnessContext, SandboxBackend,
    SandboxExecOutput, SandboxExecSpec, SeatbeltSandbox, WorkspaceJail, all_harness_tools,
    default_os_sandbox,
};
#[cfg(feature = "docker-sandbox")]
pub use rago_harness::{DockerSandbox, DockerSandboxConfig};
#[cfg(feature = "pgvector")]
pub use rago_knowledge::{CompiledPgFilter, PgBindValue, PgVectorStore, compile_pg_filter};
#[cfg(feature = "knowledge")]
pub use rago_knowledge::{
    Document, DocumentChunk, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder, SearchHit,
    SearchKnowledgeTool, StructuralChunker, VectorRecord, VectorStore,
};
#[cfg(feature = "qdrant")]
pub use rago_knowledge::{QdrantStore, compile_qdrant_filter};
#[cfg(feature = "mcp")]
pub use rago_mcp::{
    McpClient, McpManager, McpOAuthConfig, McpServerConfig, McpToolAdapter, McpTransportConfig,
};
pub use rago_provider::{ProviderRegistry, RetryPolicy, normalize_strict_json_schema};
#[cfg(feature = "security")]
pub use rago_security::{
    ApprovalDecision, AuditSink, BudgetSnapshot, BudgetTracker, CircuitBreaker, PolicyAction,
    PolicyDecision, PolicyGate, SecurityGuard, SessionApprovalCache,
};
#[cfg(feature = "skills")]
pub use rago_skills::{
    LoadSkillTool, ParsedSkill, ReadSkillResourceTool, RegisteredSkill, SkillFrontmatter,
    SkillNamespace, SkillPin, SkillRegistry, skill_meta_tools,
};
#[cfg(feature = "postgres")]
pub use rago_storage::PostgresStore;
#[cfg(feature = "sqlite")]
pub use rago_storage::{InMemoryStore, MemoryEntry, SqliteStore};
#[cfg(feature = "team")]
pub use rago_team::{
    AddTaskTool, BackgroundSubAgentHandle, ContextMode, DelegateToMemberTool, DelegationPolicy,
    DelegationRecord, HandoffMode, HandoffRequest, HandoffSignal, HandoffTool, ListTasksTool,
    ReopenTaskTool, RouteSelector, SharedTaskBoard, SwarmContextMode, SwarmRunner, TaskBoard,
    TaskItem, TaskStatus, Team, TeamFactory, TeamMode,
};
#[cfg(feature = "workflow")]
pub use rago_workflow::{
    CompiledGraph, GraphState, GraphTarget, GraphTraceEntry, StateGraphBuilder, StateMerger, Step,
    Workflow, WorkflowFactory, WorkflowState,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facade_reexports_core_and_provider_registry() {
        let registry = ProviderRegistry::new();
        assert!(registry.list_providers().contains(&"openai".to_string()));
    }
}
