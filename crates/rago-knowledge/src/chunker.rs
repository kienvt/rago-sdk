use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{EmbeddingModel, Message, Model, ModelRequest, RagoError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::store::cosine_similarity;
use crate::toc::{
    CompositeTocExtractor, DocumentOutline, TocExtractor, TocNode, floor_char_boundary,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl Document {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            content: content.into(),
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_meta(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }

    /// Computes a deterministic `blake3` content digest of the document content.
    pub fn content_hash(&self) -> String {
        blake3::hash(self.content.as_bytes()).to_hex().to_string()
    }
}

/// Classification of chunk payload for table/code-aware handling and prompt formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkKind {
    #[default]
    Text,
    Table,
    Code,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentChunk {
    pub chunk_id: String,
    pub doc_id: String,
    pub chunk_index: usize,
    pub section: Option<String>,
    pub text: String,
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Parent chunk ID when produced by `ParentChildChunker`.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Linked `TocNode::node_id` from `DocumentOutline`.
    #[serde(default)]
    pub toc_node_id: Option<String>,
    /// Full hierarchical heading breadcrumb (e.g. `"Luật AI 134 > Chương II > Điều 18"`).
    #[serde(default)]
    pub heading_path: Option<String>,
    #[serde(default)]
    pub page_range: Option<(u32, u32)>,
    #[serde(default)]
    pub byte_range: (usize, usize),
    /// Deterministic `blake3` hash of `text` for incremental delta sync.
    #[serde(default)]
    pub content_hash: String,
    #[serde(default)]
    pub chunk_kind: ChunkKind,
    /// `true` for parent context chunks (stored for Parent Expansion, excluded from direct search hits).
    #[serde(default)]
    pub is_parent: bool,
}

impl DocumentChunk {
    fn finalize_metadata(&mut self, doc: &Document) {
        self.content_hash = blake3::hash(self.text.as_bytes()).to_hex().to_string();
        self.metadata.insert("doc_id".to_string(), json!(doc.id));
        self.metadata
            .insert("doc_title".to_string(), json!(doc.title));
        if let Some(ref sec) = self.section {
            self.metadata.insert("section".to_string(), json!(sec));
        }
        if let Some(ref hp) = self.heading_path {
            self.metadata.insert("heading_path".to_string(), json!(hp));
        }
        if let Some(ref nid) = self.toc_node_id {
            self.metadata.insert("toc_node_id".to_string(), json!(nid));
        }
        if let Some(ref pid) = self.parent_id {
            self.metadata.insert("parent_id".to_string(), json!(pid));
        }
        self.metadata.insert(
            "chunk_kind".to_string(),
            serde_json::to_value(self.chunk_kind).unwrap_or_else(|_| json!("text")),
        );
        self.metadata
            .insert("is_parent".to_string(), json!(self.is_parent));
    }
}

/// Output of any `Chunker` strategy: hierarchical `DocumentOutline` + structured chunks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkingOutput {
    pub outline: DocumentOutline,
    pub chunks: Vec<DocumentChunk>,
}

/// Synchronous, zero-model chunking strategy contract.
pub trait Chunker: Send + Sync {
    fn name(&self) -> &str;
    fn chunk_document(&self, doc: &Document) -> ChunkingOutput;
}

/// Asynchronous chunking strategy contract supporting both zero-model chunkers
/// and model-assisted strategies (`SemanticChunker`, `ContextualChunker`).
#[async_trait]
pub trait AsyncChunker: Send + Sync {
    fn name(&self) -> &str;
    async fn chunk_document_async(&self, doc: &Document) -> Result<ChunkingOutput, RagoError>;
}

#[async_trait]
impl<T: Chunker + ?Sized> AsyncChunker for T {
    fn name(&self) -> &str {
        Chunker::name(self)
    }

    async fn chunk_document_async(&self, doc: &Document) -> Result<ChunkingOutput, RagoError> {
        Ok(self.chunk_document(doc))
    }
}

/// Strategy 1: Fixed-size UTF-8 character window with configurable overlap.
#[derive(Debug, Clone, Copy)]
pub struct FixedWindowChunker {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

impl Default for FixedWindowChunker {
    fn default() -> Self {
        Self::new(1000, 150)
    }
}

impl FixedWindowChunker {
    pub fn new(max_chars: usize, overlap_chars: usize) -> Self {
        let max_chars = max_chars.max(32);
        let overlap_chars = overlap_chars.min(max_chars / 2);
        Self {
            max_chars,
            overlap_chars,
        }
    }
}

impl Chunker for FixedWindowChunker {
    fn name(&self) -> &str {
        "fixed_window"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        let outline = CompositeTocExtractor.extract(&doc.id, &doc.title, &doc.content);
        let pieces = split_utf8_with_overlap(&doc.content, self.max_chars, self.overlap_chars);
        let mut chunks = Vec::with_capacity(pieces.len());
        for (idx, (text, range)) in pieces.into_iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            let mut c = DocumentChunk {
                chunk_id: format!("{}#chunk_{idx}", doc.id),
                doc_id: doc.id.clone(),
                chunk_index: idx,
                section: None,
                text,
                metadata: doc.metadata.clone(),
                parent_id: None,
                toc_node_id: None,
                heading_path: None,
                page_range: None,
                byte_range: range,
                content_hash: String::new(),
                chunk_kind: ChunkKind::Text,
                is_parent: false,
            };
            c.finalize_metadata(doc);
            chunks.push(c);
        }
        ChunkingOutput { outline, chunks }
    }
}

/// Strategy 2: Recursive character/separator splitter (`\n\n` -> `\n` -> sentence -> space)
/// with UTF-8 safe overlap.
#[derive(Debug, Clone)]
pub struct RecursiveTextChunker {
    pub max_chars: usize,
    pub overlap_chars: usize,
    pub separators: Vec<String>,
}

impl Default for RecursiveTextChunker {
    fn default() -> Self {
        Self::new(1000, 150)
    }
}

impl RecursiveTextChunker {
    pub fn new(max_chars: usize, overlap_chars: usize) -> Self {
        let max_chars = max_chars.max(48);
        let overlap_chars = overlap_chars.min(max_chars / 2);
        Self {
            max_chars,
            overlap_chars,
            separators: vec![
                "\n\n".to_string(),
                "\n".to_string(),
                ". ".to_string(),
                "! ".to_string(),
                "? ".to_string(),
                " ".to_string(),
            ],
        }
    }

    pub fn split_text(&self, text: &str) -> Vec<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let raw_units = recursive_split_units(trimmed, self.max_chars, &self.separators);
        merge_units_with_overlap(&raw_units, self.max_chars, self.overlap_chars)
    }
}

impl Chunker for RecursiveTextChunker {
    fn name(&self) -> &str {
        "recursive_text"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        let outline = CompositeTocExtractor.extract(&doc.id, &doc.title, &doc.content);
        let pieces = self.split_text(&doc.content);
        let mut chunks = Vec::with_capacity(pieces.len());
        let mut cursor = 0usize;
        for (idx, piece) in pieces.into_iter().enumerate() {
            let start = find_approx_offset(&doc.content, &piece, cursor);
            let end = (start + piece.len()).min(doc.content.len());
            cursor = start;
            let mut c = DocumentChunk {
                chunk_id: format!("{}#chunk_{idx}", doc.id),
                doc_id: doc.id.clone(),
                chunk_index: idx,
                section: None,
                text: piece,
                metadata: doc.metadata.clone(),
                parent_id: None,
                toc_node_id: None,
                heading_path: None,
                page_range: None,
                byte_range: (start, end),
                content_hash: String::new(),
                chunk_kind: ChunkKind::Text,
                is_parent: false,
            };
            c.finalize_metadata(doc);
            chunks.push(c);
        }
        ChunkingOutput { outline, chunks }
    }
}

/// Strategy 3: Structure- & TOC-aware chunker using any pluggable `TocExtractor`
/// (Markdown, Vietnamese Legal `Phần/Chương/Mục/Điều/Khoản`, Numbered Outline, HTML).
pub struct StructuralTocChunker {
    pub max_chars: usize,
    pub overlap_chars: usize,
    extractor: Arc<dyn TocExtractor>,
}

impl Default for StructuralTocChunker {
    fn default() -> Self {
        Self::new(1200, 150)
    }
}

impl StructuralTocChunker {
    pub fn new(max_chars: usize, overlap_chars: usize) -> Self {
        let max_chars = max_chars.max(64);
        let overlap_chars = overlap_chars.min(max_chars / 2);
        Self {
            max_chars,
            overlap_chars,
            extractor: Arc::new(CompositeTocExtractor),
        }
    }

    pub fn with_extractor(mut self, extractor: Arc<dyn TocExtractor>) -> Self {
        self.extractor = extractor;
        self
    }

    pub fn chunk(&self, doc: &Document) -> Vec<DocumentChunk> {
        self.chunk_document(doc).chunks
    }
}

impl Chunker for StructuralTocChunker {
    fn name(&self) -> &str {
        "structural_toc"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        let outline = self.extractor.extract(&doc.id, &doc.title, &doc.content);
        let flat = outline.flatten_nodes();
        let mut chunks = Vec::new();
        let mut chunk_index = 0usize;

        if flat.is_empty() {
            let pieces = split_utf8_with_overlap(&doc.content, self.max_chars, self.overlap_chars);
            for (piece, range) in pieces {
                if piece.trim().is_empty() {
                    continue;
                }
                let mut c = DocumentChunk {
                    chunk_id: format!("{}#chunk_{chunk_index}", doc.id),
                    doc_id: doc.id.clone(),
                    chunk_index,
                    section: None,
                    text: piece,
                    metadata: doc.metadata.clone(),
                    parent_id: None,
                    toc_node_id: None,
                    heading_path: None,
                    page_range: None,
                    byte_range: range,
                    content_hash: String::new(),
                    chunk_kind: ChunkKind::Text,
                    is_parent: false,
                };
                c.finalize_metadata(doc);
                chunks.push(c);
                chunk_index += 1;
            }
            return ChunkingOutput { outline, chunks };
        }

        // Preserve any preamble before the first heading.
        if let Some(first) = flat.first()
            && first.byte_range.0 > 0
        {
            let pre_end = floor_char_boundary(&doc.content, first.byte_range.0);
            let preamble = doc.content[..pre_end].trim();
            if !preamble.is_empty() {
                for (piece, (rel_s, rel_e)) in
                    split_utf8_with_overlap(preamble, self.max_chars, self.overlap_chars)
                {
                    let mut c = DocumentChunk {
                        chunk_id: format!("{}#chunk_{chunk_index}", doc.id),
                        doc_id: doc.id.clone(),
                        chunk_index,
                        section: None,
                        text: piece,
                        metadata: doc.metadata.clone(),
                        parent_id: None,
                        toc_node_id: None,
                        heading_path: Some(doc.title.clone()),
                        page_range: None,
                        byte_range: (rel_s, rel_e),
                        content_hash: String::new(),
                        chunk_kind: ChunkKind::Text,
                        is_parent: false,
                    };
                    c.finalize_metadata(doc);
                    chunks.push(c);
                    chunk_index += 1;
                }
            }
        }

        // Each heading owns the text between its own start and the immediately following heading's start.
        for (i, node) in flat.iter().enumerate() {
            let start = floor_char_boundary(&doc.content, node.byte_range.0);
            let next_start = flat.get(i + 1).map_or(doc.content.len(), |n| {
                floor_char_boundary(&doc.content, n.byte_range.0)
            });
            let slice_end = next_start.max(start).min(doc.content.len());
            let body = doc.content[start..slice_end].trim();
            if body.is_empty() {
                continue;
            }
            let pieces = split_utf8_with_overlap(body, self.max_chars, self.overlap_chars);
            for (piece, (rel_s, rel_e)) in pieces {
                let mut c = DocumentChunk {
                    chunk_id: format!("{}#chunk_{chunk_index}", doc.id),
                    doc_id: doc.id.clone(),
                    chunk_index,
                    section: Some(node.title.clone()),
                    text: piece,
                    metadata: doc.metadata.clone(),
                    parent_id: None,
                    toc_node_id: Some(node.node_id.clone()),
                    heading_path: Some(node.heading_path.clone()),
                    page_range: node.page_range,
                    byte_range: (start + rel_s, (start + rel_e).min(doc.content.len())),
                    content_hash: String::new(),
                    chunk_kind: ChunkKind::Text,
                    is_parent: false,
                };
                if let Some(ref canon) = node.canonical_ref {
                    c.metadata.insert("canonical_ref".to_string(), json!(canon));
                    if canon.starts_with("dieu-") {
                        c.metadata.insert("article".to_string(), json!(node.title));
                    }
                }
                c.finalize_metadata(doc);
                chunks.push(c);
                chunk_index += 1;
            }
        }

        ChunkingOutput { outline, chunks }
    }
}

/// Backward-compatible alias/wrapper preserving the exact `StructuralChunker` API from M4.
#[derive(Debug, Clone, Copy)]
pub struct StructuralChunker {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

impl Default for StructuralChunker {
    fn default() -> Self {
        Self {
            max_chars: 1200,
            overlap_chars: 150,
        }
    }
}

impl StructuralChunker {
    pub fn new(max_chars: usize, overlap_chars: usize) -> Self {
        let max_chars = max_chars.max(64);
        let overlap_chars = overlap_chars.min(max_chars / 2);
        Self {
            max_chars,
            overlap_chars,
        }
    }

    pub fn chunk(&self, doc: &Document) -> Vec<DocumentChunk> {
        StructuralTocChunker::new(self.max_chars, self.overlap_chars)
            .chunk_document(doc)
            .chunks
    }
}

impl Chunker for StructuralChunker {
    fn name(&self) -> &str {
        "structural"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        StructuralTocChunker::new(self.max_chars, self.overlap_chars).chunk_document(doc)
    }
}

/// Strategy 4: Parent-Child (Small-to-Big) chunking decorator.
/// Generates large parent chunks (`is_parent = true`) from the inner chunker and splits
/// each parent into smaller searchable child chunks pointing back via `parent_id`.
pub struct ParentChildChunker<C: Chunker> {
    pub inner: C,
    pub child_max_chars: usize,
    pub child_overlap_chars: usize,
}

impl<C: Chunker> ParentChildChunker<C> {
    pub fn new(inner: C, child_max_chars: usize, child_overlap_chars: usize) -> Self {
        let child_max_chars = child_max_chars.max(48);
        let child_overlap_chars = child_overlap_chars.min(child_max_chars / 2);
        Self {
            inner,
            child_max_chars,
            child_overlap_chars,
        }
    }
}

impl<C: Chunker> Chunker for ParentChildChunker<C> {
    fn name(&self) -> &str {
        "parent_child"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        let base = self.inner.chunk_document(doc);
        let child_splitter =
            RecursiveTextChunker::new(self.child_max_chars, self.child_overlap_chars);
        let mut out = Vec::new();
        let mut next_index = 0usize;

        for (p_idx, mut parent) in base.chunks.into_iter().enumerate() {
            let parent_id = format!("{}#parent_{p_idx}", doc.id);
            parent.chunk_id = parent_id.clone();
            parent.is_parent = true;
            parent.parent_id = None;
            parent.finalize_metadata(doc);

            let child_texts = child_splitter.split_text(&parent.text);
            if child_texts.is_empty() {
                continue;
            }
            for (c_idx, text) in child_texts.into_iter().enumerate() {
                let mut child = DocumentChunk {
                    chunk_id: format!("{}#child_{p_idx}_{c_idx}", doc.id),
                    doc_id: doc.id.clone(),
                    chunk_index: next_index,
                    section: parent.section.clone(),
                    text,
                    metadata: parent.metadata.clone(),
                    parent_id: Some(parent_id.clone()),
                    toc_node_id: parent.toc_node_id.clone(),
                    heading_path: parent.heading_path.clone(),
                    page_range: parent.page_range,
                    byte_range: parent.byte_range,
                    content_hash: String::new(),
                    chunk_kind: parent.chunk_kind,
                    is_parent: false,
                };
                child.finalize_metadata(doc);
                out.push(child);
                next_index += 1;
            }
            out.push(parent);
        }

        ChunkingOutput {
            outline: base.outline,
            chunks: out,
        }
    }
}

/// Strategy 5: Atomic Block (Table & Code-Fence) chunking decorator.
/// Keeps Markdown tables and fenced code blocks intact (tagging `ChunkKind::Table` / `ChunkKind::Code`)
/// and repeats the Markdown table header if an oversized table must be split across chunks.
pub struct AtomicBlockChunker<C: Chunker> {
    pub inner: C,
    pub max_table_chars: usize,
}

impl<C: Chunker> AtomicBlockChunker<C> {
    pub fn new(inner: C, max_table_chars: usize) -> Self {
        Self {
            inner,
            max_table_chars: max_table_chars.max(256),
        }
    }
}

impl<C: Chunker> Chunker for AtomicBlockChunker<C> {
    fn name(&self) -> &str {
        "atomic_block"
    }

    fn chunk_document(&self, doc: &Document) -> ChunkingOutput {
        let base = self.inner.chunk_document(doc);
        let mut out = Vec::new();
        let mut idx = 0usize;

        for chunk in base.chunks {
            if chunk.is_parent {
                out.push(chunk);
                continue;
            }
            let segments = segment_atomic_blocks(&chunk.text);
            if segments.len() == 1 && segments[0].0 == ChunkKind::Text {
                let mut kept = chunk;
                kept.chunk_index = idx;
                kept.finalize_metadata(doc);
                out.push(kept);
                idx += 1;
                continue;
            }

            for (kind, seg_text) in segments {
                if seg_text.trim().is_empty() {
                    continue;
                }
                let sub_pieces = if kind == ChunkKind::Table
                    && seg_text.chars().count() > self.max_table_chars
                {
                    split_markdown_table_with_header(&seg_text, self.max_table_chars)
                } else {
                    vec![seg_text]
                };
                for piece in sub_pieces {
                    let mut c = DocumentChunk {
                        chunk_id: format!("{}#block_{idx}", doc.id),
                        doc_id: doc.id.clone(),
                        chunk_index: idx,
                        section: chunk.section.clone(),
                        text: piece,
                        metadata: chunk.metadata.clone(),
                        parent_id: chunk.parent_id.clone(),
                        toc_node_id: chunk.toc_node_id.clone(),
                        heading_path: chunk.heading_path.clone(),
                        page_range: chunk.page_range,
                        byte_range: chunk.byte_range,
                        content_hash: String::new(),
                        chunk_kind: kind,
                        is_parent: false,
                    };
                    c.finalize_metadata(doc);
                    out.push(c);
                    idx += 1;
                }
            }
        }

        ChunkingOutput {
            outline: base.outline,
            chunks: out,
        }
    }
}

/// Strategy 6a: Model-agnostic Semantic Chunker.
/// Splits text into sentences, embeds them using the caller-provided `EmbeddingModel`,
/// and introduces chunk boundaries whenever adjacent cosine similarity drops below `similarity_threshold`.
pub struct SemanticChunker {
    embedder: Arc<dyn EmbeddingModel>,
    pub similarity_threshold: f32,
    pub max_chars: usize,
}

impl SemanticChunker {
    pub fn new(
        embedder: Arc<dyn EmbeddingModel>,
        similarity_threshold: f32,
        max_chars: usize,
    ) -> Self {
        Self {
            embedder,
            similarity_threshold: similarity_threshold.clamp(0.0, 1.0),
            max_chars: max_chars.max(128),
        }
    }
}

#[async_trait]
impl AsyncChunker for SemanticChunker {
    fn name(&self) -> &str {
        "semantic"
    }

    async fn chunk_document_async(&self, doc: &Document) -> Result<ChunkingOutput, RagoError> {
        let outline = CompositeTocExtractor.extract(&doc.id, &doc.title, &doc.content);
        let sentences = split_sentences(&doc.content);
        if sentences.is_empty() {
            return Ok(ChunkingOutput {
                outline,
                chunks: Vec::new(),
            });
        }
        let vectors = self.embedder.embed(&sentences).await?;
        if vectors.len() != sentences.len() {
            return Err(RagoError::Internal(
                "semantic chunker embedding count mismatch".to_string(),
            ));
        }

        let mut grouped: Vec<String> = Vec::new();
        let mut current = sentences[0].clone();
        for i in 1..sentences.len() {
            let sim = cosine_similarity(&vectors[i - 1], &vectors[i]);
            let next_len = current.chars().count() + sentences[i].chars().count() + 1;
            if sim < self.similarity_threshold || next_len > self.max_chars {
                grouped.push(current);
                current = sentences[i].clone();
            } else {
                current.push(' ');
                current.push_str(&sentences[i]);
            }
        }
        if !current.trim().is_empty() {
            grouped.push(current);
        }

        let mut chunks = Vec::with_capacity(grouped.len());
        let mut cursor = 0usize;
        for (idx, text) in grouped.into_iter().enumerate() {
            let start = find_approx_offset(&doc.content, &text, cursor);
            let end = (start + text.len()).min(doc.content.len());
            cursor = start;
            let mut c = DocumentChunk {
                chunk_id: format!("{}#sem_{idx}", doc.id),
                doc_id: doc.id.clone(),
                chunk_index: idx,
                section: None,
                text,
                metadata: doc.metadata.clone(),
                parent_id: None,
                toc_node_id: None,
                heading_path: None,
                page_range: None,
                byte_range: (start, end),
                content_hash: String::new(),
                chunk_kind: ChunkKind::Text,
                is_parent: false,
            };
            c.finalize_metadata(doc);
            chunks.push(c);
        }
        Ok(ChunkingOutput { outline, chunks })
    }
}

/// Strategy 6b: Model-agnostic Contextual Retrieval Chunker.
/// Wraps any inner `Chunker` and uses a caller-supplied `Model` to prepend a short
/// situating context sentence to each searchable chunk (degrading cleanly if the model errors).
pub struct ContextualChunker<C: Chunker> {
    pub inner: C,
    model: Arc<dyn Model>,
    pub max_doc_preview_chars: usize,
}

impl<C: Chunker> ContextualChunker<C> {
    pub fn new(inner: C, model: Arc<dyn Model>) -> Self {
        Self {
            inner,
            model,
            max_doc_preview_chars: 2400,
        }
    }
}

#[async_trait]
impl<C: Chunker> AsyncChunker for ContextualChunker<C> {
    fn name(&self) -> &str {
        "contextual"
    }

    async fn chunk_document_async(&self, doc: &Document) -> Result<ChunkingOutput, RagoError> {
        let mut output = self.inner.chunk_document(doc);
        let preview: String = doc
            .content
            .chars()
            .take(self.max_doc_preview_chars)
            .collect();

        for chunk in &mut output.chunks {
            if chunk.is_parent {
                continue;
            }
            let prompt = format!(
                "Document Title: {}\nDocument Excerpt:\n{}\n\nChunk:\n{}\n\nWrite 1 short sentence (same language as the document) situating this chunk inside the document for search retrieval.",
                doc.title, preview, chunk.text
            );
            let req = ModelRequest {
                model_id: self.model.model_id().to_string(),
                instructions: None,
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                temperature: Some(0.0),
                max_output_tokens: Some(96),
                structured_output: None,
                prompt_cache_key: None,
            };
            if let Ok(resp) = self.model.generate(req).await {
                let prefix = resp.text.trim();
                if !prefix.is_empty() {
                    chunk
                        .metadata
                        .insert("contextual_prefix".to_string(), json!(prefix));
                    chunk.text = format!("[Context: {prefix}]\n{}", chunk.text);
                    chunk.finalize_metadata(doc);
                }
            }
        }
        Ok(output)
    }
}

fn split_utf8_with_overlap(
    text: &str,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<(String, (usize, usize))> {
    let char_indices: Vec<(usize, char)> = text.char_indices().collect();
    if char_indices.len() <= max_chars {
        return vec![(text.trim().to_string(), (0, text.len()))];
    }

    let mut out = Vec::new();
    let step = max_chars.saturating_sub(overlap_chars).max(1);
    let mut start = 0usize;
    while start < char_indices.len() {
        let end = (start + max_chars).min(char_indices.len());
        let byte_start = char_indices[start].0;
        let byte_end = if end == char_indices.len() {
            text.len()
        } else {
            char_indices[end].0
        };
        let piece = text[byte_start..byte_end].trim().to_string();
        if !piece.is_empty() {
            out.push((piece, (byte_start, byte_end)));
        }
        if end == char_indices.len() {
            break;
        }
        start += step;
    }
    out
}

fn recursive_split_units(text: &str, max_chars: usize, separators: &[String]) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let Some((first_sep, rest)) = separators.split_first() else {
        return split_utf8_with_overlap(text, max_chars, 0)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
    };
    if !text.contains(first_sep.as_str()) {
        return recursive_split_units(text, max_chars, rest);
    }

    let mut out = Vec::new();
    for part in text.split(first_sep.as_str()) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() <= max_chars {
            out.push(trimmed.to_string());
        } else {
            out.extend(recursive_split_units(trimmed, max_chars, rest));
        }
    }
    out
}

fn merge_units_with_overlap(
    units: &[String],
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();

    for unit in units {
        if current.is_empty() {
            current.push_str(unit);
            continue;
        }
        let candidate_len = current.chars().count() + 1 + unit.chars().count();
        if candidate_len <= max_chars {
            current.push('\n');
            current.push_str(unit);
        } else {
            chunks.push(current.clone());
            let tail: String = current
                .chars()
                .rev()
                .take(overlap_chars)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            current = if tail.trim().is_empty() {
                unit.clone()
            } else {
                format!("{}\n{}", tail.trim(), unit)
            };
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current);
    }
    chunks
}

fn segment_atomic_blocks(text: &str) -> Vec<(ChunkKind, String)> {
    let mut segments: Vec<(ChunkKind, String)> = Vec::new();
    let mut buf = String::new();
    let mut in_code = false;
    let mut in_table = false;

    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_code {
                buf.push_str(line);
                buf.push('\n');
                segments.push((ChunkKind::Code, buf.trim().to_string()));
                buf.clear();
                in_code = false;
            } else {
                flush_segment(
                    &mut segments,
                    &mut buf,
                    if in_table {
                        ChunkKind::Table
                    } else {
                        ChunkKind::Text
                    },
                );
                in_table = false;
                in_code = true;
                buf.push_str(line);
                buf.push('\n');
            }
            continue;
        }

        if in_code {
            buf.push_str(line);
            buf.push('\n');
            continue;
        }

        let is_table_line = trimmed.starts_with('|') && trimmed.matches('|').count() >= 2;
        if is_table_line {
            if !in_table {
                flush_segment(&mut segments, &mut buf, ChunkKind::Text);
                in_table = true;
            }
            buf.push_str(line);
            buf.push('\n');
        } else {
            if in_table {
                flush_segment(&mut segments, &mut buf, ChunkKind::Table);
                in_table = false;
            }
            buf.push_str(line);
            buf.push('\n');
        }
    }

    let final_kind = if in_code {
        ChunkKind::Code
    } else if in_table {
        ChunkKind::Table
    } else {
        ChunkKind::Text
    };
    flush_segment(&mut segments, &mut buf, final_kind);
    segments
}

fn flush_segment(segments: &mut Vec<(ChunkKind, String)>, buf: &mut String, kind: ChunkKind) {
    let trimmed = buf.trim();
    if !trimmed.is_empty() {
        segments.push((kind, trimmed.to_string()));
    }
    buf.clear();
}

fn split_markdown_table_with_header(table: &str, max_chars: usize) -> Vec<String> {
    let lines: Vec<&str> = table.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() <= 2 {
        return vec![table.to_string()];
    }
    let header = format!("{}\n{}", lines[0], lines[1]);
    let mut parts = Vec::new();
    let mut current = header.clone();
    for row in lines.iter().skip(2) {
        if current.chars().count() + row.chars().count() + 1 > max_chars && current != header {
            parts.push(current);
            current = format!("{header}\n{row}");
        } else {
            current.push('\n');
            current.push_str(row);
        }
    }
    if current != header || parts.is_empty() {
        parts.push(current);
    }
    parts
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if matches!(ch, '.' | '!' | '?' | '\n') {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                sentences.push(trimmed.to_string());
            }
            current.clear();
        }
    }
    if !current.trim().is_empty() {
        sentences.push(current.trim().to_string());
    }
    sentences
}

fn find_approx_offset(haystack: &str, needle: &str, from: usize) -> usize {
    let safe_from = floor_char_boundary(haystack, from);
    let prefix: String = needle.chars().take(32).collect();
    if prefix.is_empty() {
        return safe_from;
    }
    haystack[safe_from..]
        .find(&prefix)
        .map(|rel| safe_from + rel)
        .unwrap_or(safe_from)
}

#[allow(dead_code)]
fn _assert_toc_node_ref(_: &TocNode) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_vietnamese_legal_document_by_dieu_headings() {
        let doc = Document::new(
            "law-134",
            "Luật Trí tuệ nhân tạo 134/2025/QH15",
            "Chương I: Quy định chung\nPhạm vi điều chỉnh của Luật.\n\nĐiều 1. Phân loại rủi ro AI\nHệ thống AI được phân thành 3 mức: Thấp, Trung bình, Cao.\n\nĐiều 2. Báo cáo sự cố 72 giờ\nSự cố nghiêm trọng phải được báo cáo trong vòng 72 giờ.",
        );
        let chunker = StructuralChunker::new(500, 50);
        let chunks = chunker.chunk(&doc);
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks[1].section.as_deref(),
            Some("Điều 1. Phân loại rủi ro AI")
        );
        assert!(chunks[2].text.contains("72 giờ"));
        assert!(!chunks[0].content_hash.is_empty());
    }

    #[test]
    fn overlap_chunking_handles_multibyte_vietnamese_utf8_cleanly() {
        let text = "Nghị định hướng dẫn bảo vệ dữ liệu cá nhân tiếng Việt 🚀 ".repeat(10);
        let doc = Document::new("doc-utf8", "UTF8 Test", text);
        let chunker = StructuralChunker::new(80, 20);
        let chunks = chunker.chunk(&doc);
        assert!(chunks.len() > 2);
        for c in &chunks {
            assert!(!c.text.is_empty());
        }
    }
}
