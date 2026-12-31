#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago SDK — Unified facade crate for Microkernel Core, Multi-Agent (`Team`, `Workflow`),
//! Provider, Guardian, Security, Storage, Knowledge (RAG), Harness, MCP, and Skills APIs.

#[cfg(feature = "acp")]
pub use rago_acp as acp;
pub use rago_agent as agent;
#[cfg(feature = "agui")]
pub use rago_agui as agui;
pub use rago_core as core;
#[cfg(any(
    feature = "enterprise-routing",
    feature = "enterprise-iam",
    feature = "enterprise-audit"
))]
pub use rago_enterprise as enterprise;
#[cfg(feature = "eval")]
pub use rago_eval as eval;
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

#[cfg(feature = "acp")]
pub use rago_acp::{
    ACP_PROTOCOL_VERSION, AcpClient, AcpContentBlock, AcpServer, AgentCapabilities, AgentInfo,
    ClientCapabilities, DenyAllPermissionHandler, FnPermissionHandler, FsCapabilities,
    InitializeParams, InitializeResult, McpServerSpec, PermissionHandler, PermissionOutcome,
    RequestPermissionParams, RequestPermissionResult, SessionCancelParams, SessionNewParams,
    SessionNewResult, SessionPromptParams, SessionPromptResult, SessionUpdate, SessionUpdateParams,
    StopReason,
};
pub use rago_agent::{
    Agent, AgentFactory, AsyncContextCompactor, ClientHistoryPolicy, ContextCompactor,
    LlmSummarizationCompactor, RecallMemoryTool, SaveMemoryTool, SlidingWindowCompactor,
    ToolRegistry, memory_tools,
};
#[cfg(feature = "agui")]
pub use rago_agui::{
    AgUiAdapter, AgUiContext, AgUiEvent, AgUiEventTranslator, AgUiInterrupt, AgUiMessage,
    AgUiResume, AgUiResumeStatus, AgUiRole, AgUiRunOutcome, AgUiTargetResolver, AgUiTool,
    AgUiToolCall, AgUiToolFunction, FrontendToolProxy, JsonPatchOp, RunAgentInput,
    StaticMemberResolver, agui_input_to_rago, agui_input_to_rago_input, compute_json_patch,
    encode_sse_data, parse_sse_data, translate_run_stream,
};
pub use rago_core::{
    AgentMiddleware, AgentSpec, AiRiskTier, AuditExporter, AuditRecord, BudgetSpec,
    ComplianceDirective, ComplianceHook, ComplianceIncident, ContentPart, DataClassification,
    EmbeddingModel, ErasureReport, EventVisibilitySpec, GuardianSpec, HistorySpec, HookRegistry,
    KnowledgeQuery, Member, MemoryRecord, Message, MetadataFilter, MockModel, Model, ModelRequest,
    ModelResponse, ModelRouterHook, ModelSpec, ModelStreamChunk, NoOpAuditExporter,
    NoOpComplianceHook, NoOpModelRouter, NoOpPiiDetector, NoOpRagFilter, PiiDetectorPlugin,
    PiiSpan, Principal, ProviderErrorCode, RagFilterHook, RagoError, Role, RouteDecision,
    RouteRequest, RunCheckpoint, RunContext, RunEvent, RunInput, RunOutput, RunQuery, RunRecord,
    SessionSummary, Storage, StructuredOutputSpec, TaintLevel, TeamModeSpec, TeamSpec, TokenUsage,
    Tool, ToolCallRequest, ToolCapability, ToolChoice, ToolDefinition, ToolOutput, WorkflowSpec,
};
#[cfg(feature = "eval")]
pub use rago_eval::{
    AclAuditReport, AclProbeCase, AclProbeResult, CitationCase, CitationReport, EvalCase,
    EvalJudge, EvalReport, ExactMatchJudge, GateViolation, JudgeScore, KeywordRubricJudge,
    LlmRubricJudge, QualityGate, RetrievalCase, RetrievalCaseResult, RetrievalSummary,
    evaluate_acl_leakage, evaluate_citation_grounding, evaluate_retrieval,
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
#[cfg(all(feature = "harness", feature = "postgres"))]
pub use rago_harness::PostgresReadOnlyTool;
#[cfg(feature = "harness")]
pub use rago_harness::{
    BashAstInspector, BubblewrapSandbox, CalculatorTool, CsvInspectTool, DirectSandbox,
    HarnessContext, HttpApiTool, HttpApiToolSpec, HttpFetchTool, HttpParamLocation, HttpParamSpec,
    SandboxBackend, SandboxExecOutput, SandboxExecSpec, SearxngSearch, SeatbeltSandbox,
    SqlReadOnlyTool, TavilySearch, WebSearchProvider, WebSearchResult, WebSearchTool,
    WorkspaceJail, all_harness_tools, default_os_sandbox,
};
#[cfg(feature = "docker-sandbox")]
pub use rago_harness::{DockerSandbox, DockerSandboxConfig};
#[cfg(feature = "knowledge")]
pub use rago_knowledge::{
    AsyncChunker, AtomicBlockChunker, ChunkKind, Chunker, ChunkingOutput, CompositeGraphExtractor,
    CompositeTocExtractor, ContentCipher, ContextualChunker, CrossDocCitationExtractor, Document,
    DocumentChunk, DocumentLoader, DocumentOutline, DocumentStatus, DocumentSyncRecord,
    ExternalTextExtractor, FixedWindowChunker, GetDocumentSectionTool, GetDocumentTocTool,
    GlobalCommunityQuery, GraphEdge, GraphExtractor, GraphNode, GraphNodeKind, GraphPath,
    GraphQueryMode, GraphQueryRequest, GraphQueryResult, GraphRelation, GraphSubgraph, HtmlLoader,
    HtmlTocExtractor, HttpReranker, IdentityQueryTransformer, InMemoryBm25Index,
    InMemoryGraphStore, InMemoryTocSyncStore, InMemoryVectorStore, IngestReport, JsonCsvLoader,
    KnowledgeBase, KnowledgeEngine, KnowledgeEngineBuilder, KnowledgeEngineSearchTool,
    KnowledgeGraphStore, KnowledgePreset, LexicalIndex, LlmEntityRelationExtractor, LoaderRegistry,
    LocalHashEmbedder, LocalKHopQuery, MarkdownLoader, MarkdownTocExtractor, MultiQueryTransformer,
    NoOpContentCipher, NoOpReranker, NumberedOutlineExtractor, OcrLoaderBridge, OntologySpec,
    ParentChildChunker, PathFindingQuery, PlainTextLoader, QueryKnowledgeGraphTool,
    QueryTransformer, RawDocument, ReciprocalRankFusion, RecursiveTextChunker, Reranker,
    RetrievalMode, RetrievalResult, RulePattern, RulePatternEntityExtractor, ScoreFuser, SearchHit,
    SearchKnowledgeTool, SemanticChunker, StructuralChunker, StructuralImpactQuery,
    StructuralTocChunker, SyncDiff, SyncLedger, TocExtractor, TocHierarchyExtractor, TocNode,
    TocTreeIndex, VectorRecord, VectorStore, VnLegalTocExtractor, WeightedLinearFusion,
    extract_canonical_doc_code, knowledge_tools, tokenize_vietnamese_lexical,
};
#[cfg(feature = "pgvector")]
pub use rago_knowledge::{
    CompiledPgFilter, PgBindValue, PgVectorStore, PostgresGraphStore, compile_pg_filter,
};
#[cfg(feature = "office")]
pub use rago_knowledge::{DocxLoader, SpreadsheetLoader};
#[cfg(feature = "milvus")]
pub use rago_knowledge::{MilvusStore, compile_milvus_filter};
#[cfg(feature = "neo4j")]
pub use rago_knowledge::{Neo4jGraphStore, compile_neo4j_filter};
#[cfg(feature = "opensearch")]
pub use rago_knowledge::{OpenSearchStore, compile_opensearch_filter};
#[cfg(feature = "qdrant")]
pub use rago_knowledge::{QdrantStore, compile_qdrant_filter};
#[cfg(all(feature = "knowledge", feature = "sqlite"))]
pub use rago_knowledge::{SqliteGraphStore, SqliteHybridStore};
#[cfg(feature = "mcp")]
pub use rago_mcp::{
    FnPiiMasker, KbMcpServer, McpClient, McpManager, McpOAuthConfig, McpServerConfig,
    McpToolAdapter, McpTransportConfig, NoOpPiiMasker, PiiMasker,
};
#[cfg(feature = "provider-anthropic")]
pub use rago_provider::{AnthropicConfig, AnthropicMessagesModel};
pub use rago_provider::{
    FallbackModel, ProviderRegistry, RetryPolicy, normalize_strict_json_schema,
};
#[cfg(feature = "provider-gemini")]
pub use rago_provider::{GeminiConfig, GeminiEmbeddingModel, GeminiModel};
#[cfg(feature = "provider-openai-compat")]
pub use rago_provider::{OpenAiCompatEmbeddingModel, ThinkTagMode};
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
