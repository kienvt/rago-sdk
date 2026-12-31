use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use rago_core::{
    DataClassification, EmbeddingModel, KnowledgeQuery, Message, MetadataFilter, Model,
    ModelRequest, RagFilterHook, RagoError, RunContext, RunInput, TaintLevel, Tool, ToolCapability,
    ToolDefinition, ToolOutput,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::chunker::{AsyncChunker, Document, StructuralTocChunker};
use crate::graph::{
    CompositeGraphExtractor, GlobalCommunityQuery, GraphExtractor, GraphQueryMode,
    GraphQueryRequest, GraphQueryResult, GraphSubgraph, InMemoryGraphStore, KnowledgeGraphStore,
    LocalKHopQuery, PathFindingQuery, StructuralImpactQuery,
};
use crate::lexical::{InMemoryBm25Index, LexicalIndex, ReciprocalRankFusion, ScoreFuser};
use crate::loader::{LoaderRegistry, RawDocument};
use crate::rerank::{NoOpReranker, Reranker};
use crate::store::{
    InMemoryVectorStore, SearchHit, VectorRecord, VectorStore, matches_metadata_filter,
};
use crate::sync::{
    DocumentStatus, DocumentSyncRecord, InMemoryTocSyncStore, SyncDiff, SyncLedger, TocTreeIndex,
    compute_metadata_hash,
};
use crate::toc::DocumentOutline;

#[cfg(feature = "sqlite")]
use crate::graph::SqliteGraphStore;
#[cfg(feature = "sqlite")]
use crate::sqlite_store::SqliteHybridStore;

/// Operating retrieval mode for `KnowledgeEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalMode {
    LexicalOnly,
    VectorOnly,
    Hybrid,
    #[default]
    HybridGraph,
}

/// Named configuration presets for `KnowledgeEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgePreset {
    /// Zero-model: BM25/FTS5 + TOC Tree + Structural/Citation Graph (0 LLM/embedding calls).
    ZeroModelLightweight,
    /// Local-first single-file SQLite: FTS5 + Vector + RRF + TOC + SQLite Recursive CTE Graph.
    HybridLocalFirst,
    /// Full customizable enterprise GraphRAG pipeline (pluggable Stores, Embedder, Reranker, LLM Graph).
    EnterpriseGraphRag,
}

/// Stage 1 query transformation trait (pluggable; defaults to `IdentityQueryTransformer`).
#[async_trait]
pub trait QueryTransformer: Send + Sync {
    fn name(&self) -> &str;
    async fn transform(&self, query: &str) -> Result<Vec<String>, RagoError>;
}

/// Zero-model default query transformer returning the original query unchanged.
#[derive(Debug, Default, Clone, Copy)]
pub struct IdentityQueryTransformer;

#[async_trait]
impl QueryTransformer for IdentityQueryTransformer {
    fn name(&self) -> &str {
        "identity"
    }

    async fn transform(&self, query: &str) -> Result<Vec<String>, RagoError> {
        Ok(vec![query.to_string()])
    }
}

/// Model-agnostic multi-query expansion transformer using any caller-supplied `Arc<dyn Model>`.
/// Falls back cleanly to `[original_query]` if the model fails.
pub struct MultiQueryTransformer {
    model: Arc<dyn Model>,
    max_variants: usize,
}

impl MultiQueryTransformer {
    pub fn new(model: Arc<dyn Model>, max_variants: usize) -> Self {
        Self {
            model,
            max_variants: max_variants.clamp(1, 5),
        }
    }
}

#[async_trait]
impl QueryTransformer for MultiQueryTransformer {
    fn name(&self) -> &str {
        "multi_query"
    }

    async fn transform(&self, query: &str) -> Result<Vec<String>, RagoError> {
        let mut queries = vec![query.to_string()];
        let prompt = format!(
            "Generate {} concise search query paraphrases (one per line, no numbering, same language) for:\n{}",
            self.max_variants, query
        );
        let req = ModelRequest {
            model_id: self.model.model_id().to_string(),
            messages: vec![Message::user(prompt)],
            temperature: Some(0.2),
            max_output_tokens: Some(128),
            ..Default::default()
        };
        if let Ok(resp) = self.model.generate(req).await {
            for line in resp.text.lines() {
                let clean = line.trim().trim_start_matches(['-', '*', '•', ' ']);
                if !clean.is_empty() && !queries.iter().any(|q| q.eq_ignore_ascii_case(clean)) {
                    queries.push(clean.to_string());
                    if queries.len() > self.max_variants {
                        break;
                    }
                }
            }
        }
        Ok(queries)
    }
}

/// Default tenant & namespace enforcing `RagFilterHook` (S14):
/// ALWAYS enforces `tenant_id == ctx.tenant_id` (and `namespace == query.namespace` when provided)
/// so multi-tenant knowledge bases fail closed by default.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultTenantRagFilter;

#[async_trait]
impl RagFilterHook for DefaultTenantRagFilter {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        let tenant = ctx
            .principal
            .as_ref()
            .map(|p| p.tenant_id.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(ctx.tenant_id.as_str());
        let tenant_filter = MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: if tenant.is_empty() {
                "default".to_string()
            } else {
                tenant.to_string()
            },
        };
        if let Some(ref ns) = query.namespace
            && !ns.trim().is_empty()
        {
            Ok(MetadataFilter::And(vec![
                tenant_filter,
                MetadataFilter::Equals {
                    field: "namespace".to_string(),
                    value: ns.trim().to_string(),
                },
            ]))
        } else {
            Ok(tenant_filter)
        }
    }
}

/// Report returned by `KnowledgeEngine::delete_document` (#43).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteDocumentReport {
    pub doc_id: String,
    pub lexical_deleted: u64,
    pub vectors_deleted: u64,
    pub graph_deleted: u64,
    pub outline_deleted: bool,
    pub sync_record_deleted: bool,
}

/// Detailed telemetry returned by `KnowledgeEngine::ingest_document`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestReport {
    pub doc_id: String,
    pub skipped_unchanged: bool,
    pub total_chunks: usize,
    pub chunks_embedded: usize,
    pub chunks_removed: usize,
    pub toc_nodes: usize,
    pub graph_nodes: usize,
    pub graph_edges: usize,
    pub diff: SyncDiff,
}

/// Structured result of the 6-stage `RetrievalPipeline`, compatible with
/// `High-Water Mark` data classification escalation and `Strict Grounded Citation`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetrievalResult {
    pub hits: Vec<SearchHit>,
    pub citations: Vec<serde_json::Value>,
    #[serde(default)]
    pub graph_context: Option<GraphSubgraph>,
    #[serde(default)]
    pub max_classification: Option<DataClassification>,
}

/// Unified, 100% model-agnostic **Hybrid RAG + TOC Tree + Dual-Layer Graph KB** engine.
#[derive(Clone)]
pub struct KnowledgeEngine {
    loaders: LoaderRegistry,
    chunker: Arc<dyn AsyncChunker>,
    lexical: Arc<dyn LexicalIndex>,
    vector_store: Option<Arc<dyn VectorStore>>,
    embedder: Option<Arc<dyn EmbeddingModel>>,
    toc_index: Arc<dyn TocTreeIndex>,
    sync_ledger: Arc<dyn SyncLedger>,
    graph_store: Arc<dyn KnowledgeGraphStore>,
    graph_extractor: Arc<dyn GraphExtractor>,
    filter_hook: Arc<dyn RagFilterHook>,
    query_transformer: Arc<dyn QueryTransformer>,
    fuser: Arc<dyn ScoreFuser>,
    reranker: Arc<dyn Reranker>,
    default_mode: RetrievalMode,
    expand_parents: bool,
    recall_multiplier: usize,
    embed_batch_size: usize,
    embed_max_retries: u32,
    fallback_to_lexical_on_embed_error: bool,
}

/// Fluent builder for `KnowledgeEngine`.
pub struct KnowledgeEngineBuilder {
    loaders: LoaderRegistry,
    chunker: Arc<dyn AsyncChunker>,
    lexical: Arc<dyn LexicalIndex>,
    vector_store: Option<Arc<dyn VectorStore>>,
    embedder: Option<Arc<dyn EmbeddingModel>>,
    toc_index: Arc<dyn TocTreeIndex>,
    sync_ledger: Arc<dyn SyncLedger>,
    graph_store: Arc<dyn KnowledgeGraphStore>,
    graph_extractor: Arc<dyn GraphExtractor>,
    filter_hook: Arc<dyn RagFilterHook>,
    query_transformer: Arc<dyn QueryTransformer>,
    fuser: Arc<dyn ScoreFuser>,
    reranker: Arc<dyn Reranker>,
    default_mode: RetrievalMode,
    expand_parents: bool,
    recall_multiplier: usize,
    embed_batch_size: usize,
    embed_max_retries: u32,
    fallback_to_lexical_on_embed_error: bool,
}

impl Default for KnowledgeEngineBuilder {
    fn default() -> Self {
        let toc_sync = Arc::new(InMemoryTocSyncStore::new());
        Self {
            loaders: LoaderRegistry::with_defaults(),
            chunker: Arc::new(StructuralTocChunker::default()),
            lexical: Arc::new(InMemoryBm25Index::default()),
            vector_store: Some(Arc::new(InMemoryVectorStore::new())),
            embedder: None,
            toc_index: toc_sync.clone(),
            sync_ledger: toc_sync,
            graph_store: Arc::new(InMemoryGraphStore::new()),
            graph_extractor: Arc::new(CompositeGraphExtractor::zero_model_defaults()),
            // S14: Enforce tenant & namespace pre-filtering by default instead of NoOpRagFilter!
            filter_hook: Arc::new(DefaultTenantRagFilter),
            query_transformer: Arc::new(IdentityQueryTransformer),
            fuser: Arc::new(ReciprocalRankFusion::default()),
            reranker: Arc::new(NoOpReranker),
            // #44: Default to Hybrid (lexical + vector) instead of scanning graph on every query;
            // callers opt into `RetrievalMode::HybridGraph` when graph expansion is desired.
            default_mode: RetrievalMode::Hybrid,
            expand_parents: true,
            recall_multiplier: 3,
            embed_batch_size: 64,
            embed_max_retries: 2,
            fallback_to_lexical_on_embed_error: true,
        }
    }
}

impl KnowledgeEngineBuilder {
    pub fn with_loaders(mut self, loaders: LoaderRegistry) -> Self {
        self.loaders = loaders;
        self
    }

    pub fn with_chunker(mut self, chunker: Arc<dyn AsyncChunker>) -> Self {
        self.chunker = chunker;
        self
    }

    pub fn with_lexical_index(mut self, lexical: Arc<dyn LexicalIndex>) -> Self {
        self.lexical = lexical;
        self
    }

    pub fn with_vector_store(mut self, vector_store: Arc<dyn VectorStore>) -> Self {
        self.vector_store = Some(vector_store);
        self
    }

    pub fn without_vector_store(mut self) -> Self {
        self.vector_store = None;
        self
    }

    pub fn with_embedder(mut self, embedder: Arc<dyn EmbeddingModel>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    pub fn without_embedder(mut self) -> Self {
        self.embedder = None;
        self
    }

    pub fn with_toc_index(mut self, toc_index: Arc<dyn TocTreeIndex>) -> Self {
        self.toc_index = toc_index;
        self
    }

    pub fn with_sync_ledger(mut self, sync_ledger: Arc<dyn SyncLedger>) -> Self {
        self.sync_ledger = sync_ledger;
        self
    }

    pub fn with_graph_store(mut self, graph_store: Arc<dyn KnowledgeGraphStore>) -> Self {
        self.graph_store = graph_store;
        self
    }

    pub fn with_graph_extractor(mut self, graph_extractor: Arc<dyn GraphExtractor>) -> Self {
        self.graph_extractor = graph_extractor;
        self
    }

    pub fn with_filter_hook(mut self, filter_hook: Arc<dyn RagFilterHook>) -> Self {
        self.filter_hook = filter_hook;
        self
    }

    pub fn with_query_transformer(mut self, qt: Arc<dyn QueryTransformer>) -> Self {
        self.query_transformer = qt;
        self
    }

    pub fn with_score_fuser(mut self, fuser: Arc<dyn ScoreFuser>) -> Self {
        self.fuser = fuser;
        self
    }

    pub fn with_reranker(mut self, reranker: Arc<dyn Reranker>) -> Self {
        self.reranker = reranker;
        self
    }

    pub fn with_default_mode(mut self, mode: RetrievalMode) -> Self {
        self.default_mode = mode;
        self
    }

    pub fn with_expand_parents(mut self, enabled: bool) -> Self {
        self.expand_parents = enabled;
        self
    }

    /// Configures embedding batch size and retry count for large documents (#46).
    pub fn with_embed_batching(mut self, batch_size: usize, max_retries: u32) -> Self {
        self.embed_batch_size = batch_size.max(1);
        self.embed_max_retries = max_retries;
        self
    }

    /// Controls whether hybrid search degrades gracefully to lexical/graph when embedding fails (#46).
    pub fn with_fallback_to_lexical_on_embed_error(mut self, enabled: bool) -> Self {
        self.fallback_to_lexical_on_embed_error = enabled;
        self
    }

    pub fn build(self) -> KnowledgeEngine {
        KnowledgeEngine {
            loaders: self.loaders,
            chunker: self.chunker,
            lexical: self.lexical,
            vector_store: self.vector_store,
            embedder: self.embedder,
            toc_index: self.toc_index,
            sync_ledger: self.sync_ledger,
            graph_store: self.graph_store,
            graph_extractor: self.graph_extractor,
            filter_hook: self.filter_hook,
            query_transformer: self.query_transformer,
            fuser: self.fuser,
            reranker: self.reranker,
            default_mode: self.default_mode,
            expand_parents: self.expand_parents,
            recall_multiplier: self.recall_multiplier,
            embed_batch_size: self.embed_batch_size,
            embed_max_retries: self.embed_max_retries,
            fallback_to_lexical_on_embed_error: self.fallback_to_lexical_on_embed_error,
        }
    }
}

impl KnowledgeEngine {
    /// Returns a customizable builder (`KnowledgePreset::EnterpriseGraphRag`).
    pub fn builder() -> KnowledgeEngineBuilder {
        KnowledgeEngineBuilder::default()
    }

    /// Preset 1 (`ZeroModelLightweight`, In-Memory): BM25 + TOC Tree + Structural/Citation Graph,
    /// requiring ZERO embedding model and ZERO LLM calls.
    pub fn zero_model_in_memory() -> Self {
        Self::builder()
            .without_embedder()
            .without_vector_store()
            .with_default_mode(RetrievalMode::HybridGraph)
            .build()
    }

    /// Preset 1 (`ZeroModelLightweight`, SQLite): Single-file SQLite FTS5 + TOC + Recursive CTE Graph,
    /// requiring ZERO embedding model and ZERO LLM calls.
    #[cfg(feature = "sqlite")]
    pub async fn zero_model_sqlite(path_or_url: &str) -> Result<Self, RagoError> {
        let hybrid = Arc::new(SqliteHybridStore::connect(path_or_url).await?);
        let graph = Arc::new(SqliteGraphStore::from_pool(hybrid.pool().clone()).await?);
        Ok(Self::builder()
            .with_lexical_index(hybrid.clone())
            .with_toc_index(hybrid.clone())
            .with_sync_ledger(hybrid)
            .without_vector_store()
            .without_embedder()
            .with_graph_store(graph)
            .with_default_mode(RetrievalMode::HybridGraph)
            .build())
    }

    /// Preset 2 (`HybridLocalFirst`, SQLite): Single-file SQLite FTS5 + Vector BLOB + RRF +
    /// TOC Tree + SQLite Recursive CTE Graph with any caller-supplied `EmbeddingModel`.
    #[cfg(feature = "sqlite")]
    pub async fn hybrid_sqlite(
        path_or_url: &str,
        embedder: Arc<dyn EmbeddingModel>,
    ) -> Result<Self, RagoError> {
        let hybrid = Arc::new(SqliteHybridStore::connect(path_or_url).await?);
        let graph = Arc::new(SqliteGraphStore::from_pool(hybrid.pool().clone()).await?);
        Ok(Self::builder()
            .with_lexical_index(hybrid.clone())
            .with_vector_store(hybrid.clone())
            .with_toc_index(hybrid.clone())
            .with_sync_ledger(hybrid)
            .with_embedder(embedder)
            .with_graph_store(graph)
            .with_default_mode(RetrievalMode::HybridGraph)
            .build())
    }

    pub fn graph_store(&self) -> &Arc<dyn KnowledgeGraphStore> {
        &self.graph_store
    }

    pub fn toc_index(&self) -> &Arc<dyn TocTreeIndex> {
        &self.toc_index
    }

    pub fn vector_store(&self) -> Option<&Arc<dyn VectorStore>> {
        self.vector_store.as_ref()
    }

    /// Loads a `RawDocument` through `LoaderRegistry` and ingests it incrementally.
    pub async fn ingest_raw(&self, raw: &RawDocument) -> Result<IngestReport, RagoError> {
        let doc = self.loaders.load(raw).await?;
        self.ingest_document(&doc).await
    }

    /// Incrementally ingests a `Document` using `blake3` delta diffing:
    /// - Skips all re-embedding when the document is unchanged (`chunks_embedded = 0`).
    /// - Re-embeds ONLY added/modified non-parent chunks when parts of the document change.
    /// - Updates `LexicalIndex`, `VectorStore` (if configured), `TocTreeIndex`, `KnowledgeGraphStore`, and `SyncLedger`.
    pub async fn ingest_document(&self, doc: &Document) -> Result<IngestReport, RagoError> {
        // S14: Stamp default tenant_id when caller omitted it so DefaultTenantRagFilter works
        // seamlessly for single-tenant callers while still strictly isolating explicit tenants!
        let mut normalized_doc = doc.clone();
        normalized_doc
            .metadata
            .entry("tenant_id".to_string())
            .or_insert_with(|| json!("default"));
        let doc = &normalized_doc;

        let output = self.chunker.chunk_document_async(doc).await?;
        let doc_hash = doc.content_hash();
        let metadata_hash = compute_metadata_hash(&doc.metadata);

        let mut chunk_hashes = BTreeMap::new();
        for c in &output.chunks {
            chunk_hashes.insert(c.chunk_id.clone(), c.content_hash.clone());
        }

        let existing = self.sync_ledger.get_sync_record(&doc.id).await?;
        // S36: every index below is keyed by document ID, so writing to another tenant's ID would
        // replace that tenant's document.
        let tenant_id = doc.metadata.get("tenant_id").and_then(|v| v.as_str());
        if let Some(owner) = existing.as_ref().and_then(|r| r.tenant_id.as_deref())
            && owner != tenant_id.unwrap_or("default")
        {
            return Err(RagoError::InvalidSpec(
                "document ID already belongs to another tenant; scope it with `scope_doc_id_for_tenant`"
                    .to_string(),
            ));
        }
        // S15: Compare BOTH content hash AND metadata/ACL hash so permission changes re-sync!
        let diff = SyncDiff::compute_with_metadata(
            existing.as_ref(),
            &doc_hash,
            &metadata_hash,
            &chunk_hashes,
        );

        if diff.doc_unchanged {
            return Ok(IngestReport {
                doc_id: doc.id.clone(),
                skipped_unchanged: true,
                total_chunks: output.chunks.len(),
                chunks_embedded: 0,
                chunks_removed: 0,
                toc_nodes: output.outline.flatten_nodes().len(),
                graph_nodes: 0,
                graph_edges: 0,
                diff,
            });
        }

        // Remove stale chunks from lexical & vector indexes.
        let mut chunks_removed = 0usize;
        if !diff.removed.is_empty() {
            chunks_removed += self.lexical.delete_by_ids(&diff.removed).await? as usize;
            if let Some(ref vs) = self.vector_store {
                let _ = vs.delete_by_ids(&diff.removed).await?;
            }
        }

        let changed_ids: BTreeSet<&str> = diff
            .added
            .iter()
            .chain(diff.modified.iter())
            .map(String::as_str)
            .collect();

        let changed_chunks: Vec<_> = output
            .chunks
            .iter()
            .filter(|c| changed_ids.contains(c.chunk_id.as_str()))
            .cloned()
            .collect();

        if !changed_chunks.is_empty() {
            self.lexical.upsert_chunks(changed_chunks.clone()).await?;
        }

        // #46: Batch embedding calls with bounded retry so large documents never blow provider limits!
        let mut chunks_embedded = 0usize;
        if let (Some(embedder), Some(vs)) = (&self.embedder, &self.vector_store) {
            let to_embed: Vec<_> = changed_chunks
                .iter()
                .filter(|c| !c.is_parent)
                .cloned()
                .collect();
            for batch in to_embed.chunks(self.embed_batch_size.max(1)) {
                let texts: Vec<String> = batch.iter().map(|c| c.text.clone()).collect();
                let embeddings =
                    embed_with_retry(embedder.as_ref(), &texts, self.embed_max_retries).await?;
                if embeddings.len() != batch.len() {
                    return Err(RagoError::Internal(
                        "embedding count mismatch during KnowledgeEngine ingestion".to_string(),
                    ));
                }
                let records: Vec<VectorRecord> = batch
                    .iter()
                    .cloned()
                    .zip(embeddings)
                    .map(|(chunk, embedding)| VectorRecord {
                        id: chunk.chunk_id,
                        doc_id: chunk.doc_id,
                        text: chunk.text,
                        embedding,
                        metadata: chunk.metadata,
                    })
                    .collect();
                chunks_embedded += records.len();
                vs.upsert(records).await?;
            }
        }

        let status = doc
            .metadata
            .get("effective_status")
            .and_then(|v| v.as_str())
            .map(|s| match s.to_lowercase().as_str() {
                "amended" => DocumentStatus::Amended,
                "repealed" => DocumentStatus::Repealed,
                _ => DocumentStatus::Active,
            })
            .unwrap_or(DocumentStatus::Active);

        let toc_nodes = output.outline.flatten_nodes().len();
        self.toc_index
            .upsert_outline(output.outline.clone(), doc.content.clone(), status)
            .await?;

        // Refresh Graph KB for this document (deleting old doc-owned nodes/edges first on update).
        if existing.is_some() {
            let _ = self.graph_store.delete_by_doc(&doc.id).await?;
        }
        let subgraph = self
            .graph_extractor
            .extract(doc, &output.outline, &output.chunks)
            .await?;
        let graph_nodes = subgraph.nodes.len();
        let graph_edges = subgraph.edges.len();
        self.graph_store.upsert_subgraph(subgraph).await?;

        let tenant_id = doc
            .metadata
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .map(String::from);
        let subject_id = doc
            .metadata
            .get("subject_id")
            .and_then(|v| v.as_str())
            .map(String::from);

        self.sync_ledger
            .upsert_sync_record(DocumentSyncRecord {
                doc_id: doc.id.clone(),
                content_hash: doc_hash,
                metadata_hash,
                tenant_id,
                subject_id,
                chunk_hashes,
                status,
                effective_from: doc
                    .metadata
                    .get("effective_from")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                effective_to: doc
                    .metadata
                    .get("effective_to")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                updated_at: Utc::now(),
            })
            .await?;

        Ok(IngestReport {
            doc_id: doc.id.clone(),
            skipped_unchanged: false,
            total_chunks: output.chunks.len(),
            chunks_embedded,
            chunks_removed,
            toc_nodes,
            graph_nodes,
            graph_edges,
            diff,
        })
    }

    /// Executes the 6-stage **Pre-Filtered Hybrid Retrieval Pipeline**:
    /// 0. `RagFilterHook` Pre-Filter (mandatory)
    /// 1. `QueryTransformer`
    /// 2. Parallel Recall (Lexical + Vector + Graph K-Hop)
    /// 3. `ScoreFuser` (RRF / Weighted)
    /// 4. `Reranker` (NoOp / HTTP)
    /// 5. Parent Expansion + Grounded Citations + High-Water Mark.
    pub async fn search_hybrid(
        &self,
        ctx: &RunContext,
        query: &KnowledgeQuery,
        mode_override: Option<RetrievalMode>,
    ) -> Result<RetrievalResult, RagoError> {
        // Stage 0: Mandatory Pre-Filter ACL
        let filter = self.filter_hook.build_filter(ctx, query).await?;
        let mode = mode_override.unwrap_or(self.default_mode);
        let top_k = query.top_k.max(1);
        let candidate_k = (top_k * self.recall_multiplier).max(10);

        // Stage 1: Query Transformation
        let queries = self.query_transformer.transform(&query.text).await?;

        // Stage 2: Multi-Branch Recall
        let mut branch_lists: Vec<(&str, Vec<SearchHit>)> = Vec::new();
        let mut graph_context: Option<GraphSubgraph> = None;

        let run_lexical = matches!(
            mode,
            RetrievalMode::LexicalOnly | RetrievalMode::Hybrid | RetrievalMode::HybridGraph
        );
        let run_vector = matches!(
            mode,
            RetrievalMode::VectorOnly | RetrievalMode::Hybrid | RetrievalMode::HybridGraph
        ) && self.embedder.is_some()
            && self.vector_store.is_some();
        let run_graph = matches!(mode, RetrievalMode::HybridGraph);

        if run_lexical {
            let mut lex_hits = Vec::new();
            for q in &queries {
                let hits = self.lexical.search_lexical(q, candidate_k, &filter).await?;
                lex_hits.extend(hits);
            }
            dedup_keep_best(&mut lex_hits);
            branch_lists.push(("lexical", lex_hits));
        }

        if run_vector && let (Some(embedder), Some(vs)) = (&self.embedder, &self.vector_store) {
            match embed_with_retry(embedder.as_ref(), &queries, self.embed_max_retries).await {
                Ok(embeddings) => {
                    let mut vec_hits = Vec::new();
                    for emb in embeddings {
                        let hits = vs.search(&emb, candidate_k, &filter).await?;
                        vec_hits.extend(hits);
                    }
                    dedup_keep_best(&mut vec_hits);
                    branch_lists.push(("vector", vec_hits));
                }
                Err(err) => {
                    // #46: Degrade gracefully to lexical/graph when embedding service is down!
                    if self.fallback_to_lexical_on_embed_error && run_lexical {
                        tracing::warn!(
                            error = %err,
                            "embedding failed during hybrid search; degrading gracefully to lexical/graph recall"
                        );
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        if run_graph {
            let gres =
                LocalKHopQuery::execute(self.graph_store.as_ref(), &query.text, 2, &filter, 24)
                    .await?;
            if !gres.subgraph.is_empty() {
                // Convert authorized graph evidence chunk IDs into a recall branch!
                let mut graph_hits = Vec::new();
                for (rank, cid) in gres.evidence_chunk_ids.iter().enumerate() {
                    if let Some(chunk) = self.lexical.get_chunk_by_id(cid).await?
                        && matches_metadata_filter(&chunk.metadata, &filter)
                    {
                        graph_hits.push(SearchHit {
                            id: chunk.chunk_id,
                            doc_id: chunk.doc_id,
                            text: chunk.text,
                            score: 1.0 / (rank as f32 + 1.0),
                            metadata: chunk.metadata,
                        });
                    }
                }
                if !graph_hits.is_empty() {
                    branch_lists.push(("graph", graph_hits));
                }
                graph_context = Some(gres.subgraph);
            }
        }

        // Stage 3: Score Fusion
        let fused = if branch_lists.len() == 1 {
            let mut single = branch_lists.pop().map(|(_, h)| h).unwrap_or_default();
            single.truncate(candidate_k);
            single
        } else {
            self.fuser.fuse(&branch_lists, candidate_k)
        };

        // Stage 4: Reranking
        let mut hits = self.reranker.rerank(&query.text, fused, top_k).await?;

        // Stage 5: Parent Expansion (with defense-in-depth ACL check & #47 deduplication!)
        // + Grounded Citations + HWM
        if self.expand_parents {
            let mut seen_parents: HashSet<String> = HashSet::new();
            let mut deduped_hits: Vec<SearchHit> = Vec::with_capacity(hits.len());
            for mut hit in hits {
                if let Some(parent_id) = hit
                    .metadata
                    .get("parent_id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                {
                    if !seen_parents.insert(parent_id.clone()) {
                        // #47: Parent passage already included by a higher-ranked sibling hit!
                        continue;
                    }
                    if let Some(parent) = self.lexical.get_chunk_by_id(&parent_id).await?
                        && matches_metadata_filter(&parent.metadata, &filter)
                    {
                        hit.metadata
                            .insert("matched_child_text".to_string(), json!(hit.text));
                        hit.metadata
                            .insert("expanded_parent_id".to_string(), json!(parent.chunk_id));
                        hit.text = parent.text;
                    }
                }
                deduped_hits.push(hit);
            }
            hits = deduped_hits;
        }

        let (max_classification, citations) = extract_compliance_metadata(&hits);
        Ok(RetrievalResult {
            hits,
            citations,
            graph_context,
            max_classification,
        })
    }

    /// Executes any of the 4 common Graph KB query strategies under mandatory `RagFilterHook` ACL.
    pub async fn query_graph(
        &self,
        ctx: &RunContext,
        req: &GraphQueryRequest,
    ) -> Result<GraphQueryResult, RagoError> {
        let filter = self
            .filter_hook
            .build_filter(
                ctx,
                &KnowledgeQuery {
                    text: req.query.clone(),
                    top_k: req.limit.max(1),
                    namespace: None,
                },
            )
            .await?;

        match req.mode {
            GraphQueryMode::Impact => {
                StructuralImpactQuery::execute(
                    self.graph_store.as_ref(),
                    &req.query,
                    req.max_hops,
                    &filter,
                    req.limit,
                )
                .await
            }
            GraphQueryMode::LocalKHop => {
                LocalKHopQuery::execute(
                    self.graph_store.as_ref(),
                    &req.query,
                    req.max_hops,
                    &filter,
                    req.limit,
                )
                .await
            }
            GraphQueryMode::ShortestPath => {
                let target = req.target.as_deref().unwrap_or("");
                PathFindingQuery::execute(
                    self.graph_store.as_ref(),
                    &req.query,
                    target,
                    req.max_hops,
                    &filter,
                )
                .await
            }
            GraphQueryMode::GlobalCommunity => {
                GlobalCommunityQuery::execute(
                    self.graph_store.as_ref(),
                    &req.query,
                    &filter,
                    req.limit,
                )
                .await
            }
        }
    }

    /// Retrieves the authorized `DocumentOutline` for `doc_id` (enforcing `RagFilterHook` ACL).
    pub async fn get_authorized_outline(
        &self,
        ctx: &RunContext,
        doc_id: &str,
    ) -> Result<Option<DocumentOutline>, RagoError> {
        let filter = self
            .filter_hook
            .build_filter(
                ctx,
                &KnowledgeQuery {
                    text: doc_id.to_string(),
                    top_k: 1,
                    namespace: None,
                },
            )
            .await?;

        // Resolve by doc_id or canonical_code.
        let outline = match self.toc_index.get_outline(doc_id).await? {
            Some(o) => Some(o),
            None => self.toc_index.find_outline_by_code(doc_id).await?,
        };
        let Some(outline) = outline else {
            return Ok(None);
        };

        // Check ACL against the document's graph node when present.
        if !matches!(filter, MetadataFilter::None) {
            let doc_node_id = format!("doc::{}", outline.doc_id);
            let allowed = self.graph_store.get_node(&doc_node_id, &filter).await?;
            if allowed.is_none() {
                return Ok(None);
            }
        }
        Ok(Some(outline))
    }

    /// Retrieves the authorized section text and any incoming/outgoing legal impact edges
    /// (`AMENDS`, `REPLACES`, `IMPLEMENTS`, `REFERENCES`) for a specific TOC node.
    pub async fn get_authorized_section(
        &self,
        ctx: &RunContext,
        doc_id: &str,
        toc_node_id: &str,
    ) -> Result<Option<(String, GraphQueryResult)>, RagoError> {
        let Some(outline) = self.get_authorized_outline(ctx, doc_id).await? else {
            return Ok(None);
        };
        let Some(node) = outline.find_node(toc_node_id) else {
            return Ok(None);
        };
        let Some(text) = self
            .toc_index
            .get_section_text(&outline.doc_id, &node.node_id)
            .await?
        else {
            return Ok(None);
        };
        let impact = self
            .query_graph(
                ctx,
                &GraphQueryRequest {
                    mode: GraphQueryMode::Impact,
                    query: node.node_id.clone(),
                    target: None,
                    max_hops: 1,
                    limit: 20,
                },
            )
            .await?;
        Ok(Some((text, impact)))
    }

    /// Auto-RAG context augmentation updating `ctx.data_classification` (High-Water Mark)
    /// and `ctx.metadata["rago.retrieved_citations"]`.
    pub async fn augment_input_with_context(
        &self,
        ctx: &mut RunContext,
        mut input: RunInput,
        top_k: usize,
    ) -> Result<RunInput, RagoError> {
        let res = self
            .search_hybrid(
                ctx,
                &KnowledgeQuery {
                    text: input.message.clone(),
                    top_k,
                    namespace: None,
                },
                None,
            )
            .await?;

        if let Some(level) = res.max_classification {
            ctx.elevate_data_classification(level);
        }
        if !res.citations.is_empty() {
            ctx.metadata.insert(
                "rago.retrieved_citations".to_string(),
                serde_json::Value::Array(res.citations),
            );
        }
        if res.hits.is_empty()
            && res
                .graph_context
                .as_ref()
                .is_none_or(GraphSubgraph::is_empty)
        {
            return Ok(input);
        }

        let mut block = String::from("[Retrieved Knowledge Context]\n");
        for (i, hit) in res.hits.iter().enumerate() {
            let section = hit
                .metadata
                .get("heading_path")
                .or_else(|| hit.metadata.get("section"))
                .and_then(|v| v.as_str())
                .unwrap_or(&hit.doc_id);
            block.push_str(&format!(
                "[{}] (doc={}, section={}, score={:.3})\n{}\n\n",
                i + 1,
                hit.doc_id,
                section,
                hit.score,
                hit.text
            ));
        }
        if let Some(ref g) = res.graph_context {
            let rendered = g.render_compact();
            if !rendered.is_empty() {
                block.push_str("[Related Knowledge Graph Links]\n");
                block.push_str(&rendered);
                block.push('\n');
            }
        }
        block.push_str("[User Question]\n");
        block.push_str(&input.message);
        input.message = block;
        Ok(input)
    }

    /// Permanently deletes a single document across ALL 5 stores: Lexical, Vector, Graph,
    /// TOC Outline (including stored full text), and SyncLedger (#43).
    pub async fn delete_document(&self, doc_id: &str) -> Result<DeleteDocumentReport, RagoError> {
        let lexical_deleted = self.lexical.delete_by_doc(doc_id).await?;
        let vectors_deleted = if let Some(ref vs) = self.vector_store {
            vs.delete_by_doc(doc_id).await?
        } else {
            0
        };
        let graph_deleted = self.graph_store.delete_by_doc(doc_id).await?;
        let had_outline = self.toc_index.get_outline(doc_id).await?.is_some();
        self.toc_index.delete_outline(doc_id).await?;
        let had_sync = self.sync_ledger.get_sync_record(doc_id).await?.is_some();
        self.sync_ledger.delete_sync_record(doc_id).await?;
        Ok(DeleteDocumentReport {
            doc_id: doc_id.to_string(),
            lexical_deleted,
            vectors_deleted,
            graph_deleted,
            outline_deleted: had_outline,
            sync_record_deleted: had_sync,
        })
    }

    /// Complete Right-to-Erasure across ALL 5 stores: Lexical, Vector, Knowledge Graph,
    /// TOC Outlines (which store full document text!), and SyncLedger (S16).
    pub async fn erase_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let subject_docs = self
            .sync_ledger
            .list_doc_ids_by_subject(tenant_id, subject_id)
            .await?;

        let mut total = self
            .lexical
            .delete_by_subject(tenant_id, subject_id)
            .await?;
        if let Some(ref vs) = self.vector_store {
            total += vs.delete_by_subject(tenant_id, subject_id).await?;
        }
        total += self
            .graph_store
            .delete_by_subject(tenant_id, subject_id)
            .await?;

        // S16: Purge matching TOC outlines (full content!) and sync ledger records so zero PII
        // remains and future re-ingestion of the same doc_id is never skipped.
        for doc_id in subject_docs {
            self.toc_index.delete_outline(&doc_id).await?;
            self.sync_ledger.delete_sync_record(&doc_id).await?;
            total += 1;
        }
        Ok(total)
    }
}

async fn embed_with_retry(
    embedder: &dyn EmbeddingModel,
    texts: &[String],
    max_retries: u32,
) -> Result<Vec<Vec<f32>>, RagoError> {
    let mut attempt = 0u32;
    loop {
        match embedder.embed(texts).await {
            Ok(vecs) => return Ok(vecs),
            Err(err) => {
                if attempt >= max_retries {
                    return Err(err);
                }
                attempt += 1;
                let backoff_ms = 25u64.saturating_mul(1u64 << attempt.min(5));
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
        }
    }
}

#[async_trait]
impl rago_core::KnowledgeRetriever for KnowledgeEngine {
    async fn retrieve(
        &self,
        ctx: &RunContext,
        query: &str,
    ) -> Result<Vec<rago_core::RetrievedContext>, RagoError> {
        let res = self
            .search_hybrid(
                ctx,
                &KnowledgeQuery {
                    text: query.to_string(),
                    top_k: 5,
                    namespace: None,
                },
                None,
            )
            .await?;
        Ok(res
            .hits
            .into_iter()
            .map(|h| {
                let title = h
                    .metadata
                    .get("section_path")
                    .or_else(|| h.metadata.get("title"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let data_classification = h
                    .metadata
                    .get("data_classification")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u8::try_from(n).ok())
                    .and_then(|n| DataClassification::try_from(n).ok())
                    .unwrap_or(DataClassification::Level1Public);
                rago_core::RetrievedContext {
                    content: h.text,
                    source_id: h.doc_id,
                    title,
                    score: Some(h.score),
                    data_classification,
                    metadata: h.metadata,
                }
            })
            .collect())
    }
}

fn dedup_keep_best(hits: &mut Vec<SearchHit>) {
    let mut best: BTreeMap<String, SearchHit> = BTreeMap::new();
    for hit in hits.drain(..) {
        match best.get(&hit.id) {
            Some(prev) if prev.score >= hit.score => {}
            _ => {
                best.insert(hit.id.clone(), hit);
            }
        }
    }
    let mut out: Vec<SearchHit> = best.into_values().collect();
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    *hits = out;
}

fn extract_compliance_metadata(
    hits: &[SearchHit],
) -> (Option<DataClassification>, Vec<serde_json::Value>) {
    let mut max_class: Option<DataClassification> = None;
    let mut citations = Vec::with_capacity(hits.len());

    for hit in hits {
        if let Some(raw_level) = hit
            .metadata
            .get("data_classification")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .and_then(|n| DataClassification::try_from(n).ok())
        {
            max_class = Some(match max_class {
                Some(prev) => prev.max(raw_level),
                None => raw_level,
            });
        }
        let mut entry = serde_json::Map::new();
        entry.insert("chunk_id".to_string(), json!(hit.id));
        entry.insert("doc_id".to_string(), json!(hit.doc_id));
        for key in [
            "doc_number",
            "issued_date",
            "effective_status",
            "article",
            "clause",
            "section",
            "heading_path",
            "toc_node_id",
        ] {
            if let Some(val) = hit.metadata.get(key) {
                entry.insert(key.to_string(), val.clone());
            }
        }
        citations.push(serde_json::Value::Object(entry));
    }

    (max_class, citations)
}

// ============================================================================
// 4 Standard Agentic Tools (`knowledge_tools(engine)`)
// ============================================================================

/// Returns all 4 standard Agentic Knowledge & Graph Tools bound to `engine`:
/// `search_knowledge`, `query_knowledge_graph`, `get_document_toc`, `get_document_section`.
pub fn knowledge_tools(engine: Arc<KnowledgeEngine>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(KnowledgeEngineSearchTool::new(Arc::clone(&engine))),
        Arc::new(QueryKnowledgeGraphTool::new(Arc::clone(&engine))),
        Arc::new(GetDocumentTocTool::new(Arc::clone(&engine))),
        Arc::new(GetDocumentSectionTool::new(engine)),
    ]
}

#[derive(Deserialize, JsonSchema)]
struct EngineSearchArgs {
    /// Natural-language search query.
    query: String,
    /// Maximum number of authorized hits to return (default 5).
    top_k: Option<usize>,
    /// Optional retrieval mode: "lexical_only", "vector_only", "hybrid", or "hybrid_graph".
    mode: Option<RetrievalMode>,
    /// Optional knowledge namespace.
    namespace: Option<String>,
}

/// Agentic Tool 1: `search_knowledge` powered by `KnowledgeEngine` (Hybrid + Graph + Rerank + Parent Expansion).
pub struct KnowledgeEngineSearchTool {
    engine: Arc<KnowledgeEngine>,
}

impl KnowledgeEngineSearchTool {
    pub fn new(engine: Arc<KnowledgeEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Tool for KnowledgeEngineSearchTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(EngineSearchArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "search_knowledge".to_string(),
            description: "Hybrid search across internal knowledge base (Lexical BM25/FTS5 + Vector + Knowledge Graph + Parent Expansion) respecting ACL pre-filters.".to_string(),
            parameters_schema: schema,
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(
        &self,
        ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let parsed: EngineSearchArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "search_knowledge".to_string(),
                reason: e.to_string(),
            })?;
        let res = self
            .engine
            .search_hybrid(
                ctx,
                &KnowledgeQuery {
                    text: parsed.query,
                    top_k: parsed.top_k.unwrap_or(5).clamp(1, 50),
                    namespace: parsed.namespace,
                },
                parsed.mode,
            )
            .await?;

        let mut output = ToolOutput::untrusted(serde_json::to_string_pretty(&res)?);
        if let Some(level) = res.max_classification {
            output.metadata.insert(
                "max_data_classification".to_string(),
                json!(u8::from(level)),
            );
        }
        output.metadata.insert(
            "retrieved_citations".to_string(),
            serde_json::Value::Array(res.citations),
        );
        Ok(output)
    }
}

#[derive(Deserialize, JsonSchema)]
struct GraphQueryToolArgs {
    /// Query strategy: "impact", "local_k_hop", "shortest_path", or "global_community".
    mode: GraphQueryMode,
    /// Primary query, document code (e.g. "134/2025/QH15"), section ref, or entity name.
    query: String,
    /// Target document/node when mode is "shortest_path".
    target: Option<String>,
    /// Maximum graph traversal depth (1..=4, default 2).
    max_hops: Option<usize>,
    /// Maximum nodes returned (default 25).
    limit: Option<usize>,
}

/// Agentic Tool 2: `query_knowledge_graph` for ACL-aware impact analysis, K-hop traversal, and path finding.
pub struct QueryKnowledgeGraphTool {
    engine: Arc<KnowledgeEngine>,
}

impl QueryKnowledgeGraphTool {
    pub fn new(engine: Arc<KnowledgeEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Tool for QueryKnowledgeGraphTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(GraphQueryToolArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "query_knowledge_graph".to_string(),
            description: "Query the ACL-aware Knowledge Graph to trace document amendments, replacements, implementing decrees, entity neighborhoods, or shortest paths.".to_string(),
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
        let parsed: GraphQueryToolArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "query_knowledge_graph".to_string(),
                reason: e.to_string(),
            })?;
        let res = self
            .engine
            .query_graph(
                ctx,
                &GraphQueryRequest {
                    mode: parsed.mode,
                    query: parsed.query,
                    target: parsed.target,
                    max_hops: parsed.max_hops.unwrap_or(2).clamp(1, 4),
                    limit: parsed.limit.unwrap_or(25).clamp(1, 100),
                },
            )
            .await?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&res)?))
    }
}

#[derive(Deserialize, JsonSchema)]
struct GetDocTocArgs {
    /// Document ID or canonical document code (e.g. "law-134" or "134/2025/QH15").
    doc_id: String,
}

/// Agentic Tool 3: `get_document_toc` enabling PageIndex-style tree navigation over document outlines.
pub struct GetDocumentTocTool {
    engine: Arc<KnowledgeEngine>,
}

impl GetDocumentTocTool {
    pub fn new(engine: Arc<KnowledgeEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Tool for GetDocumentTocTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(GetDocTocArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "get_document_toc".to_string(),
            description: "Inspect the hierarchical Table of Contents (TOC) of an authorized document before reading specific sections.".to_string(),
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
        let parsed: GetDocTocArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "get_document_toc".to_string(),
                reason: e.to_string(),
            })?;
        match self
            .engine
            .get_authorized_outline(ctx, &parsed.doc_id)
            .await?
        {
            Some(outline) => Ok(ToolOutput::ok(
                json!({
                    "doc_id": outline.doc_id,
                    "doc_title": outline.doc_title,
                    "canonical_code": outline.canonical_code,
                    "compact_toc": outline.render_compact_toc(),
                    "outline": outline,
                })
                .to_string(),
            )),
            None => Ok(ToolOutput::error(format!(
                "document '{}' not found or not authorized",
                parsed.doc_id
            ))),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct GetDocSectionArgs {
    /// Document ID or canonical document code.
    doc_id: String,
    /// TOC node ID or canonical ref (e.g. "dieu-18" or full toc_node_id from get_document_toc).
    section_id: String,
}

/// Agentic Tool 4: `get_document_section` reading the exact authorized text of a TOC section
/// along with any Graph KB impact edges (`AMENDS`, `REPLACES`, `IMPLEMENTS`) affecting that section.
pub struct GetDocumentSectionTool {
    engine: Arc<KnowledgeEngine>,
}

impl GetDocumentSectionTool {
    pub fn new(engine: Arc<KnowledgeEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Tool for GetDocumentSectionTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(GetDocSectionArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "get_document_section".to_string(),
            description: "Read the exact full text of a specific document section (by TOC node_id or canonical ref like 'dieu-18') together with any amending/replacing documents from the Knowledge Graph.".to_string(),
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
        let parsed: GetDocSectionArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "get_document_section".to_string(),
                reason: e.to_string(),
            })?;
        match self
            .engine
            .get_authorized_section(ctx, &parsed.doc_id, &parsed.section_id)
            .await?
        {
            Some((text, impact)) => Ok(ToolOutput::ok(serde_json::to_string_pretty(&json!({
                "doc_id": parsed.doc_id,
                "section_id": parsed.section_id,
                "text": text,
                "graph_impact": impact,
            }))?)),
            None => Ok(ToolOutput::error(format!(
                "section '{}' in document '{}' not found or not authorized",
                parsed.section_id, parsed.doc_id
            ))),
        }
    }
}
