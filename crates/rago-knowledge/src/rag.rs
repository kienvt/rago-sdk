use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    DataClassification, EmbeddingModel, KnowledgeQuery, KnowledgeRetriever, RagFilterHook,
    RagoError, RetrievedContext, RunContext, RunInput, TaintLevel, Tool, ToolCapability,
    ToolDefinition, ToolOutput,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::chunker::{Document, StructuralChunker};
use crate::engine::DefaultTenantRagFilter;
use crate::store::{
    SearchHit, VectorRecord, VectorStore, scope_doc_id_for_tenant, unscope_doc_id_for_tenant,
};

/// Unified Knowledge Base coordinating structural chunking, embeddings, `VectorStore`,
/// and mandatory Pre-Filtered `RagFilterHook`.
#[derive(Clone)]
pub struct KnowledgeBase {
    store: Arc<dyn VectorStore>,
    embedder: Arc<dyn EmbeddingModel>,
    filter_hook: Arc<dyn RagFilterHook>,
    chunker: StructuralChunker,
}

impl KnowledgeBase {
    /// Creates a new `KnowledgeBase` with fail-closed [`DefaultTenantRagFilter`] enabled by default (S23).
    /// Call `.with_filter_hook(...)` to customize or explicitly opt out for single-tenant/unit tests.
    pub fn new(store: Arc<dyn VectorStore>, embedder: Arc<dyn EmbeddingModel>) -> Self {
        Self {
            store,
            embedder,
            filter_hook: Arc::new(DefaultTenantRagFilter),
            chunker: StructuralChunker::default(),
        }
    }

    pub fn with_filter_hook(mut self, hook: Arc<dyn RagFilterHook>) -> Self {
        self.filter_hook = hook;
        self
    }

    pub fn with_chunker(mut self, chunker: StructuralChunker) -> Self {
        self.chunker = chunker;
        self
    }

    /// Chunks, embeds, and upserts a `Document` into the configured `VectorStore`.
    /// Automatically stamps `"tenant_id": "default"` when omitted so single-tenant callers
    /// work seamlessly with [`DefaultTenantRagFilter`] (S23).
    pub async fn ingest_document(&self, doc: &Document) -> Result<usize, RagoError> {
        let mut normalized_doc = doc.clone();
        normalized_doc
            .metadata
            .entry("tenant_id".to_string())
            .or_insert_with(|| json!("default"));
        // S36: `delete_by_doc` and chunk IDs are keyed by document ID alone, so the ID itself has
        // to tell tenants apart. Already scoped IDs (from `rago-server`) are kept as they are.
        let tenant_id = normalized_doc
            .metadata
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        let raw_id = unscope_doc_id_for_tenant(&tenant_id, &doc.id);
        normalized_doc.id = scope_doc_id_for_tenant(&tenant_id, &raw_id);
        let chunks = self.chunker.chunk(&normalized_doc);
        if chunks.is_empty() {
            return Ok(0);
        }
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let embeddings = self.embedder.embed(&texts).await?;
        if embeddings.len() != chunks.len() {
            return Err(RagoError::Internal(
                "embedding count mismatch during document ingestion".to_string(),
            ));
        }

        let records: Vec<VectorRecord> = chunks
            .into_iter()
            .zip(embeddings)
            .map(|(chunk, embedding)| VectorRecord {
                id: chunk.chunk_id,
                doc_id: chunk.doc_id,
                text: chunk.text,
                embedding,
                metadata: chunk.metadata,
            })
            .collect();
        let count = records.len();
        // #115: Remove any previous chunks of this document before upserting so re-ingesting
        // a shorter or edited version never leaves stale trailing chunks behind.
        self.store
            .delete_by_doc_for_tenant(&tenant_id, &normalized_doc.id)
            .await?;
        if raw_id != normalized_doc.id {
            // Copy written under the unscoped ID by v0.4.0 or earlier.
            self.store
                .delete_by_doc_for_tenant(&tenant_id, &raw_id)
                .await?;
        }
        self.store.upsert(records).await?;
        Ok(count)
    }

    /// Executes a **Pre-Filtered** RAG query: ALWAYS runs `RagFilterHook::build_filter`
    /// BEFORE `VectorStore::search`.
    pub async fn search(
        &self,
        ctx: &RunContext,
        query: &KnowledgeQuery,
    ) -> Result<Vec<SearchHit>, RagoError> {
        let filter = self.filter_hook.build_filter(ctx, query).await?;
        let vecs = self
            .embedder
            .embed(std::slice::from_ref(&query.text))
            .await?;
        let query_vec = vecs.into_iter().next().ok_or_else(|| {
            RagoError::Internal("embedder returned empty vector list".to_string())
        })?;
        let mut hits = self.store.search(&query_vec, query.top_k, &filter).await?;
        for hit in &mut hits {
            let owner = hit
                .metadata
                .get("tenant_id")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            hit.doc_id = unscope_doc_id_for_tenant(owner, &hit.doc_id);
            hit.id = unscope_doc_id_for_tenant(owner, &hit.id);
        }
        Ok(hits)
    }
}

#[async_trait]
impl KnowledgeRetriever for KnowledgeBase {
    async fn retrieve(
        &self,
        ctx: &RunContext,
        query: &str,
    ) -> Result<Vec<RetrievedContext>, RagoError> {
        let hits = self
            .search(
                ctx,
                &KnowledgeQuery {
                    text: query.to_string(),
                    top_k: 5,
                    namespace: None,
                },
            )
            .await?;
        Ok(hits
            .into_iter()
            .map(|h| {
                let title = h
                    .metadata
                    .get("title")
                    .or_else(|| h.metadata.get("section_path"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let data_classification = h
                    .metadata
                    .get("data_classification")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u8::try_from(n).ok())
                    .and_then(|n| DataClassification::try_from(n).ok())
                    .unwrap_or(DataClassification::Level1Public);
                RetrievedContext {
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

impl KnowledgeBase {
    /// **Auto-RAG:** Retrieves top-K authorized passages before an Agent turn and prepends them
    /// as grounded context to `RunInput`.
    pub async fn augment_input(
        &self,
        ctx: &RunContext,
        input: RunInput,
        top_k: usize,
    ) -> Result<RunInput, RagoError> {
        let mut cloned_ctx = ctx.clone();
        self.augment_input_with_context(&mut cloned_ctx, input, top_k)
            .await
    }

    /// **Auto-RAG (Context-Aware):** Retrieves top-K authorized passages, elevates
    /// `ctx.data_classification` according to the High-Water Mark of retrieved documents,
    /// and records retrieved citation anchors in `ctx.metadata["rago.retrieved_citations"]`.
    pub async fn augment_input_with_context(
        &self,
        ctx: &mut RunContext,
        mut input: RunInput,
        top_k: usize,
    ) -> Result<RunInput, RagoError> {
        let hits = self
            .search(
                ctx,
                &KnowledgeQuery {
                    text: input.message.clone(),
                    top_k,
                    namespace: None,
                },
            )
            .await?;

        let (max_class, citations) = extract_hits_compliance_metadata(&hits);
        if let Some(level) = max_class {
            ctx.elevate_data_classification(level);
        }
        if !citations.is_empty() {
            ctx.metadata.insert(
                "rago.retrieved_citations".to_string(),
                serde_json::Value::Array(citations),
            );
        }

        if hits.is_empty() {
            return Ok(input);
        }

        let mut block = String::from("[Retrieved Knowledge Context]\n");
        for (i, hit) in hits.iter().enumerate() {
            let section = hit
                .metadata
                .get("section")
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
        block.push_str("[User Question]\n");
        block.push_str(&input.message);
        input.message = block;
        Ok(input)
    }

    /// Right-to-Erasure passthrough to `VectorStore::delete_by_subject`.
    pub async fn erase_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        self.store.delete_by_subject(tenant_id, subject_id).await
    }
}

#[derive(Deserialize, JsonSchema)]
struct SearchKnowledgeArgs {
    /// Natural-language search query.
    query: String,
    /// Maximum number of authorized chunks to retrieve (defaults to 5).
    top_k: Option<usize>,
    /// Optional knowledge namespace.
    namespace: Option<String>,
}

/// **Agentic RAG** tool (`search_knowledge`) allowing Agents to query `KnowledgeBase` on demand
/// while strictly enforcing `RagFilterHook` pre-filtering.
pub struct SearchKnowledgeTool {
    kb: Arc<KnowledgeBase>,
}

impl SearchKnowledgeTool {
    pub fn new(kb: Arc<KnowledgeBase>) -> Self {
        Self { kb }
    }
}

#[async_trait]
impl Tool for SearchKnowledgeTool {
    fn definition(&self) -> ToolDefinition {
        let schema = serde_json::to_value(schemars::schema_for!(SearchKnowledgeArgs))
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        ToolDefinition {
            name: "search_knowledge".to_string(),
            description:
                "Search internal knowledge base documents respecting access-control pre-filters."
                    .to_string(),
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
        let parsed: SearchKnowledgeArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "search_knowledge".to_string(),
                reason: e.to_string(),
            })?;

        let hits = self
            .kb
            .search(
                ctx,
                &KnowledgeQuery {
                    text: parsed.query,
                    top_k: parsed.top_k.unwrap_or(5).clamp(1, 50),
                    namespace: parsed.namespace,
                },
            )
            .await?;

        let (max_class, citations) = extract_hits_compliance_metadata(&hits);
        let mut output = ToolOutput::untrusted(serde_json::to_string_pretty(&hits)?);
        if let Some(level) = max_class {
            output.metadata.insert(
                "max_data_classification".to_string(),
                json!(u8::from(level)),
            );
        }
        output.metadata.insert(
            "retrieved_citations".to_string(),
            serde_json::Value::Array(citations),
        );
        Ok(output)
    }
}

fn extract_hits_compliance_metadata(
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
        ] {
            if let Some(val) = hit.metadata.get(key) {
                entry.insert(key.to_string(), val.clone());
            }
        }
        citations.push(serde_json::Value::Object(entry));
    }

    (max_class, citations)
}
