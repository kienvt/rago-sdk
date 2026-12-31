#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod chunker;
pub mod embedder;
pub mod engine;
pub mod graph;
pub mod lexical;
pub mod loader;
#[cfg(feature = "milvus")]
pub mod milvus;
#[cfg(feature = "office")]
pub mod office;
#[cfg(feature = "opensearch")]
pub mod opensearch;
#[cfg(feature = "pgvector")]
pub mod pgvector;
#[cfg(feature = "qdrant")]
pub mod qdrant;
pub mod rag;
pub mod rerank;
#[cfg(feature = "sqlite")]
pub mod sqlite_store;
pub mod store;
pub mod sync;
pub mod toc;

pub use chunker::{
    AsyncChunker, AtomicBlockChunker, ChunkKind, Chunker, ChunkingOutput, ContextualChunker,
    Document, DocumentChunk, FixedWindowChunker, ParentChildChunker, RecursiveTextChunker,
    SemanticChunker, StructuralChunker, StructuralTocChunker,
};
pub use embedder::LocalHashEmbedder;
pub use engine::{
    DefaultTenantRagFilter, DeleteDocumentReport, GetDocumentSectionTool, GetDocumentTocTool,
    IdentityQueryTransformer, IngestReport, KnowledgeEngine, KnowledgeEngineBuilder,
    KnowledgeEngineSearchTool, KnowledgePreset, MultiQueryTransformer, QueryKnowledgeGraphTool,
    QueryTransformer, RetrievalMode, RetrievalResult, knowledge_tools,
};
#[cfg(feature = "pgvector")]
pub use graph::PostgresGraphStore;
#[cfg(feature = "sqlite")]
pub use graph::SqliteGraphStore;
pub use graph::{
    CompositeGraphExtractor, CrossDocCitationExtractor, GlobalCommunityQuery, GraphEdge,
    GraphExtractor, GraphNode, GraphNodeKind, GraphPath, GraphQueryMode, GraphQueryRequest,
    GraphQueryResult, GraphRelation, GraphSubgraph, InMemoryGraphStore, KnowledgeGraphStore,
    LlmEntityRelationExtractor, LocalKHopQuery, OntologySpec, PathFindingQuery, RulePattern,
    RulePatternEntityExtractor, StructuralImpactQuery, TocHierarchyExtractor,
};
#[cfg(feature = "neo4j")]
pub use graph::{Neo4jGraphStore, compile_neo4j_filter};
pub use lexical::{
    InMemoryBm25Index, LexicalIndex, ReciprocalRankFusion, ScoreFuser, WeightedLinearFusion,
    tokenize_vietnamese_lexical,
};
pub use loader::{
    DocumentLoader, ExternalTextExtractor, HtmlLoader, JsonCsvLoader, LoaderRegistry,
    MarkdownLoader, OcrLoaderBridge, PlainTextLoader, RawDocument,
};
#[cfg(feature = "milvus")]
pub use milvus::{MilvusStore, compile_milvus_filter};
#[cfg(feature = "office")]
pub use office::{DocxLoader, SpreadsheetLoader};
#[cfg(feature = "opensearch")]
pub use opensearch::{OpenSearchStore, compile_opensearch_filter};
#[cfg(feature = "pgvector")]
pub use pgvector::{
    CompiledPgFilter, PgBindValue, PgVectorStore, build_pgvector_hnsw_index_sql, compile_pg_filter,
};
#[cfg(feature = "qdrant")]
pub use qdrant::{QdrantStore, compile_qdrant_filter};
pub use rag::{KnowledgeBase, SearchKnowledgeTool};
pub use rerank::{HttpReranker, NoOpReranker, Reranker};
#[cfg(feature = "sqlite")]
pub use sqlite_store::SqliteHybridStore;
pub use store::{
    InMemoryVectorStore, SearchHit, VectorRecord, VectorStore, cosine_similarity,
    matches_metadata_filter, scope_doc_id_for_tenant, unscope_doc_id_for_tenant,
};
pub use sync::{
    ContentCipher, DocumentStatus, DocumentSyncRecord, InMemoryTocSyncStore, NoOpContentCipher,
    SyncDiff, SyncLedger, TocTreeIndex,
};
pub use toc::{
    CompositeTocExtractor, DocumentOutline, HtmlTocExtractor, MarkdownTocExtractor,
    NumberedOutlineExtractor, TocExtractor, TocNode, VnLegalTocExtractor,
    extract_canonical_doc_code,
};
