use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use rago_core::{Message, Model, ModelRequest, RagoError};
use regex::Regex;
use serde::Deserialize;

use crate::chunker::{Document, DocumentChunk};
use crate::graph::schema::{
    GraphEdge, GraphNode, GraphNodeKind, GraphRelation, GraphSubgraph, OntologySpec,
};
use crate::toc::{DocumentOutline, TocNode, slugify_ref};

/// Pluggable Graph Extractor trait converting a document, its `DocumentOutline`, and its chunks
/// into nodes & edges for `KnowledgeGraphStore`.
#[async_trait]
pub trait GraphExtractor: Send + Sync {
    fn name(&self) -> &str;
    async fn extract(
        &self,
        doc: &Document,
        outline: &DocumentOutline,
        chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError>;
}

/// Runs multiple `GraphExtractor`s and merges their produced subgraphs.
#[derive(Default)]
pub struct CompositeGraphExtractor {
    extractors: Vec<Arc<dyn GraphExtractor>>,
}

impl CompositeGraphExtractor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Default zero-LLM structural graph pipeline (`TocHierarchyExtractor` + `CrossDocCitationExtractor`).
    pub fn zero_model_defaults() -> Self {
        let mut comp = Self::new();
        comp.push(Arc::new(TocHierarchyExtractor));
        comp.push(Arc::new(CrossDocCitationExtractor));
        comp
    }

    pub fn push(&mut self, extractor: Arc<dyn GraphExtractor>) {
        self.extractors.push(extractor);
    }
}

#[async_trait]
impl GraphExtractor for CompositeGraphExtractor {
    fn name(&self) -> &str {
        "composite_graph"
    }

    async fn extract(
        &self,
        doc: &Document,
        outline: &DocumentOutline,
        chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError> {
        let mut merged = GraphSubgraph::default();
        for ext in &self.extractors {
            let sub = ext.extract(doc, outline, chunks).await?;
            merged.merge(sub);
        }
        Ok(merged)
    }
}

/// Extractor 1 (0 LLM): Builds structural hierarchy
/// `Document -[HAS_SECTION]-> Section -[HAS_SECTION]-> SubSection`
/// and assigns deterministic `canonical_key`s so cross-document citations resolve automatically.
#[derive(Debug, Default, Clone, Copy)]
pub struct TocHierarchyExtractor;

#[async_trait]
impl GraphExtractor for TocHierarchyExtractor {
    fn name(&self) -> &str {
        "toc_hierarchy"
    }

    async fn extract(
        &self,
        doc: &Document,
        outline: &DocumentOutline,
        _chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError> {
        let mut sub = GraphSubgraph::default();
        let doc_node_id = format!("doc::{}", doc.id);
        let doc_canon_code = outline.canonical_code.as_deref().map(str::to_lowercase);
        let doc_canon_key = doc_canon_code
            .as_ref()
            .map(|c| format!("doc:{c}"))
            .or_else(|| Some(format!("doc:{}", doc.id.to_lowercase())));

        sub.nodes.push(GraphNode {
            node_id: doc_node_id.clone(),
            kind: GraphNodeKind::Document,
            label: doc.title.clone(),
            canonical_key: doc_canon_key,
            doc_id: Some(doc.id.clone()),
            summary: outline.canonical_code.clone(),
            metadata: doc.metadata.clone(),
        });

        for root in &outline.roots {
            emit_toc_node(doc, &doc_node_id, doc_canon_code.as_deref(), root, &mut sub);
        }
        Ok(sub)
    }
}

fn emit_toc_node(
    doc: &Document,
    parent_node_id: &str,
    doc_canon_code: Option<&str>,
    node: &TocNode,
    sub: &mut GraphSubgraph,
) {
    let sec_canon = node.canonical_ref.as_deref().map(|r| match doc_canon_code {
        Some(code) => format!("sec:{code}#{}", r.to_lowercase()),
        None => format!("sec:{}#{}", doc.id.to_lowercase(), r.to_lowercase()),
    });

    sub.nodes.push(GraphNode {
        node_id: node.node_id.clone(),
        kind: GraphNodeKind::Section,
        label: node.title.clone(),
        canonical_key: sec_canon,
        doc_id: Some(doc.id.clone()),
        summary: Some(node.heading_path.clone()),
        metadata: doc.metadata.clone(),
    });

    sub.edges.push(GraphEdge {
        edge_id: format!("edge::has_sec::{}::{}", parent_node_id, node.node_id),
        from_id: parent_node_id.to_string(),
        to_id: node.node_id.clone(),
        relation: GraphRelation::HasSection,
        weight: 1.0,
        doc_id: Some(doc.id.clone()),
        evidence_chunk_id: None,
        evidence_snippet: Some(node.heading_path.clone()),
        metadata: doc.metadata.clone(),
    });

    for child in &node.children {
        emit_toc_node(doc, &node.node_id, doc_canon_code, child, sub);
    }
}

static VN_CITE_CODE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b([0-9]{1,4}/[0-9]{4}/(?:QH[0-9]{1,2}|NĐ-CP|ND-CP|TT-[A-ZĐ0-9-]+|QĐ-[A-ZĐ0-9-]+|QD-[A-ZĐ0-9-]+|NQ-[A-ZĐ0-9-]+|VBHN-[A-ZĐ0-9-]+|CT-[A-ZĐ0-9-]+))\b",
    )
    .ok()
});

static DIEU_MENTION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)Điều\s+([0-9]+[a-z]?)").ok());

static MD_LINK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[[^\]]+\]\(([^)#\s]+\.md)(?:#([a-zA-Z0-9_-]+))?\)").ok());

static WIKI_LINK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[\[([^\]|#]+)(?:#([^\]|]+))?(?:\|[^\]]+)?\]\]").ok());

/// Extractor 2 (0 LLM): Detects cross-document citations in Vietnamese legal/admin docs
/// (`134/2025/QH15`, `142/2026/NĐ-CP`, `Điều 18 Luật 134/2025/QH15`) as well as Markdown
/// (`[text](target.md#sec)`) and Wiki links (`[[doc#sec]]`), classifying edge relations
/// (`AMENDS`, `REPLACES`, `IMPLEMENTS`, `REFERENCES`) and emitting auto-resolving `StubTarget` nodes.
#[derive(Debug, Default, Clone, Copy)]
pub struct CrossDocCitationExtractor;

#[async_trait]
impl GraphExtractor for CrossDocCitationExtractor {
    fn name(&self) -> &str {
        "cross_doc_citation"
    }

    async fn extract(
        &self,
        doc: &Document,
        outline: &DocumentOutline,
        chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError> {
        let mut sub = GraphSubgraph::default();
        let self_code = outline.canonical_code.as_deref().map(str::to_lowercase);
        let doc_node_id = format!("doc::{}", doc.id);

        // Scan each non-parent chunk (or fall back to full doc content) for exact evidence provenance.
        let scan_items: Vec<(String, Option<String>, &str)> = if chunks.is_empty() {
            vec![(doc_node_id.clone(), None, doc.content.as_str())]
        } else {
            chunks
                .iter()
                .filter(|c| !c.is_parent)
                .map(|c| {
                    let src_node = c.toc_node_id.clone().unwrap_or_else(|| doc_node_id.clone());
                    (src_node, Some(c.chunk_id.clone()), c.text.as_str())
                })
                .collect()
        };

        for (src_node_id, chunk_id, text) in scan_items {
            // 1. Vietnamese legal/admin canonical document citations
            if let Some(code_re) = VN_CITE_CODE_RE.as_ref() {
                for m in code_re.find_iter(text) {
                    let target_code = m.as_str().to_uppercase();
                    let target_code_low = target_code.to_lowercase();
                    if self_code.as_deref() == Some(target_code_low.as_str()) {
                        continue;
                    }

                    let window = extract_context_window(text, m.start(), m.end(), 140);
                    let (relation, is_passive) = classify_citation_relation_with_direction(&window);

                    // Check if a specific Điều (Article) is mentioned right before the document code.
                    let before_win = extract_before_window(text, m.start(), 80);
                    let target_dieu = DIEU_MENTION_RE
                        .as_ref()
                        .and_then(|re| re.captures_iter(&before_win).last())
                        .and_then(|c| c.get(1))
                        .map(|n| format!("dieu-{}", n.as_str().to_lowercase()));

                    // Emit link to target document stub (reversing edge direction for passive voice #49).
                    let doc_canon = format!("doc:{target_code_low}");
                    let doc_stub_id = format!("stub::{doc_canon}");
                    sub.nodes.push(GraphNode {
                        node_id: doc_stub_id.clone(),
                        kind: GraphNodeKind::StubTarget,
                        label: target_code.clone(),
                        canonical_key: Some(doc_canon),
                        doc_id: None,
                        summary: Some(format!("Referenced document {target_code}")),
                        metadata: doc.metadata.clone(),
                    });
                    let (from_doc, to_doc) = if is_passive {
                        (doc_stub_id.clone(), src_node_id.clone())
                    } else {
                        (src_node_id.clone(), doc_stub_id.clone())
                    };
                    sub.edges.push(GraphEdge {
                        edge_id: format!(
                            "edge::cite::{}::{}::{}",
                            from_doc,
                            relation.as_str(),
                            to_doc
                        ),
                        from_id: from_doc,
                        to_id: to_doc,
                        relation,
                        weight: 1.0,
                        doc_id: Some(doc.id.clone()),
                        evidence_chunk_id: chunk_id.clone(),
                        evidence_snippet: Some(window.clone()),
                        metadata: doc.metadata.clone(),
                    });

                    // If a specific Điều is cited, also emit a fine-grained section-level link!
                    if let Some(dieu_ref) = target_dieu {
                        let sec_canon = format!("sec:{target_code_low}#{dieu_ref}");
                        let sec_stub_id = format!("stub::{sec_canon}");
                        sub.nodes.push(GraphNode {
                            node_id: sec_stub_id.clone(),
                            kind: GraphNodeKind::StubTarget,
                            label: format!("{target_code} ({dieu_ref})"),
                            canonical_key: Some(sec_canon),
                            doc_id: None,
                            summary: Some(format!(
                                "Referenced section {dieu_ref} of {target_code}"
                            )),
                            metadata: doc.metadata.clone(),
                        });
                        let (from_sec, to_sec) = if is_passive {
                            (sec_stub_id.clone(), src_node_id.clone())
                        } else {
                            (src_node_id.clone(), sec_stub_id.clone())
                        };
                        sub.edges.push(GraphEdge {
                            edge_id: format!(
                                "edge::cite_sec::{}::{}::{}",
                                from_sec,
                                relation.as_str(),
                                to_sec
                            ),
                            from_id: from_sec,
                            to_id: to_sec,
                            relation,
                            weight: 1.2,
                            doc_id: Some(doc.id.clone()),
                            evidence_chunk_id: chunk_id.clone(),
                            evidence_snippet: Some(window),
                            metadata: doc.metadata.clone(),
                        });
                    }
                }
            }

            // 2. Markdown relative links: [label](target.md#anchor)
            if let Some(md_re) = MD_LINK_RE.as_ref() {
                for caps in md_re.captures_iter(text) {
                    if let Some(target_file) = caps.get(1) {
                        let stem = target_file
                            .as_str()
                            .rsplit('/')
                            .next()
                            .unwrap_or(target_file.as_str())
                            .trim_end_matches(".md")
                            .to_lowercase();
                        if stem == doc.id.to_lowercase() {
                            continue;
                        }
                        let anchor = caps.get(2).map(|a| slugify_ref(a.as_str()));
                        let (canon, label) = match anchor {
                            Some(ref a) if !a.is_empty() => {
                                (format!("sec:{stem}#{a}"), format!("{stem}#{a}"))
                            }
                            _ => (format!("doc:{stem}"), stem.clone()),
                        };
                        let stub_id = format!("stub::{canon}");
                        sub.nodes.push(GraphNode {
                            node_id: stub_id.clone(),
                            kind: GraphNodeKind::StubTarget,
                            label,
                            canonical_key: Some(canon),
                            doc_id: None,
                            summary: None,
                            metadata: doc.metadata.clone(),
                        });
                        sub.edges.push(GraphEdge {
                            edge_id: format!("edge::mdlink::{}::{}", src_node_id, stub_id),
                            from_id: src_node_id.clone(),
                            to_id: stub_id,
                            relation: GraphRelation::References,
                            weight: 1.0,
                            doc_id: Some(doc.id.clone()),
                            evidence_chunk_id: chunk_id.clone(),
                            evidence_snippet: caps.get(0).map(|m| m.as_str().to_string()),
                            metadata: doc.metadata.clone(),
                        });
                    }
                }
            }

            // 3. Wiki links: [[doc_id#section]]
            if let Some(wiki_re) = WIKI_LINK_RE.as_ref() {
                for caps in wiki_re.captures_iter(text) {
                    if let Some(target_doc) = caps.get(1) {
                        let stem = target_doc.as_str().trim().to_lowercase();
                        if stem.is_empty() || stem == doc.id.to_lowercase() {
                            continue;
                        }
                        let anchor = caps.get(2).map(|a| slugify_ref(a.as_str()));
                        let (canon, label) = match anchor {
                            Some(ref a) if !a.is_empty() => {
                                (format!("sec:{stem}#{a}"), format!("{stem}#{a}"))
                            }
                            _ => (format!("doc:{stem}"), stem.clone()),
                        };
                        let stub_id = format!("stub::{canon}");
                        sub.nodes.push(GraphNode {
                            node_id: stub_id.clone(),
                            kind: GraphNodeKind::StubTarget,
                            label,
                            canonical_key: Some(canon),
                            doc_id: None,
                            summary: None,
                            metadata: doc.metadata.clone(),
                        });
                        sub.edges.push(GraphEdge {
                            edge_id: format!("edge::wiki::{}::{}", src_node_id, stub_id),
                            from_id: src_node_id.clone(),
                            to_id: stub_id,
                            relation: GraphRelation::References,
                            weight: 1.0,
                            doc_id: Some(doc.id.clone()),
                            evidence_chunk_id: chunk_id.clone(),
                            evidence_snippet: caps.get(0).map(|m| m.as_str().to_string()),
                            metadata: doc.metadata.clone(),
                        });
                    }
                }
            }
        }

        Ok(sub)
    }
}

/// Classifies legal citation relations and detects passive-voice constructions
/// (e.g. `"được sửa đổi bởi"`, `"bị thay thế bởi"`, `"amended by"`) so the edge direction
/// reverses (`cited_doc -> current_doc`) instead of inverting legal provenance (#49).
fn classify_citation_relation_with_direction(context: &str) -> (GraphRelation, bool) {
    let lower = context.to_lowercase();
    let is_passive = [
        "được sửa đổi",
        "bị sửa đổi",
        "được bổ sung",
        "bị bổ sung",
        "được thay thế",
        "bị thay thế",
        "được bãi bỏ",
        "bị bãi bỏ",
        "được hủy bỏ",
        "bị hủy bỏ",
        "sửa đổi bởi",
        "bổ sung bởi",
        "thay thế bởi",
        "bãi bỏ bởi",
        "hủy bỏ bởi",
        "amended by",
        "modified by",
        "replaced by",
        "superseded by",
        "repealed by",
        "implemented by",
    ]
    .iter()
    .any(|marker| lower.contains(marker));

    let rel = if lower.contains("sửa đổi")
        || lower.contains("bổ sung")
        || lower.contains("amends")
        || lower.contains("amended")
        || lower.contains("modifies")
        || lower.contains("modified")
    {
        GraphRelation::Amends
    } else if lower.contains("thay thế")
        || lower.contains("bãi bỏ")
        || lower.contains("hủy bỏ")
        || lower.contains("replaces")
        || lower.contains("replaced")
        || lower.contains("supersedes")
        || lower.contains("superseded")
        || lower.contains("repealed")
    {
        GraphRelation::Replaces
    } else if lower.contains("hướng dẫn")
        || lower.contains("quy định chi tiết")
        || lower.contains("thi hành")
        || lower.contains("implements")
        || lower.contains("implemented")
    {
        GraphRelation::Implements
    } else {
        GraphRelation::References
    };
    (rel, is_passive && rel != GraphRelation::References)
}

fn extract_context_window(text: &str, start: usize, end: usize, radius_chars: usize) -> String {
    let before: String = text[..start]
        .chars()
        .rev()
        .take(radius_chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let matched = &text[start..end];
    let after: String = text[end..].chars().take(radius_chars / 2).collect();
    format!("{before}{matched}{after}")
        .replace('\n', " ")
        .trim()
        .to_string()
}

fn extract_before_window(text: &str, start: usize, chars: usize) -> String {
    text[..start]
        .chars()
        .rev()
        .take(chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// Configurable rule/regex entity pattern for `RulePatternEntityExtractor`.
#[derive(Debug, Clone)]
pub struct RulePattern {
    pub entity_type: String,
    pub pattern: Regex,
}

impl RulePattern {
    pub fn new(entity_type: impl Into<String>, regex_str: &str) -> Result<Self, RagoError> {
        let pattern = Regex::new(regex_str)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid entity rule regex: {e}")))?;
        Ok(Self {
            entity_type: entity_type.into(),
            pattern,
        })
    }
}

/// Extractor 3 (0 LLM): Extracts domain entities using caller-defined regex/keyword rules
/// and connects chunks/sections via `MENTIONS` edges.
#[derive(Debug, Clone, Default)]
pub struct RulePatternEntityExtractor {
    rules: Vec<RulePattern>,
}

impl RulePatternEntityExtractor {
    pub fn new(rules: Vec<RulePattern>) -> Self {
        Self { rules }
    }
}

#[async_trait]
impl GraphExtractor for RulePatternEntityExtractor {
    fn name(&self) -> &str {
        "rule_pattern_entity"
    }

    async fn extract(
        &self,
        doc: &Document,
        _outline: &DocumentOutline,
        chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError> {
        let mut sub = GraphSubgraph::default();
        let doc_node_id = format!("doc::{}", doc.id);

        for chunk in chunks.iter().filter(|c| !c.is_parent) {
            let src_id = chunk
                .toc_node_id
                .clone()
                .unwrap_or_else(|| doc_node_id.clone());
            for rule in &self.rules {
                for m in rule.pattern.find_iter(&chunk.text) {
                    let label = m.as_str().trim();
                    if label.is_empty() {
                        continue;
                    }
                    let slug = slugify_ref(label);
                    let tenant_slug = doc
                        .metadata
                        .get("tenant_id")
                        .and_then(|v| v.as_str())
                        .map(slugify_ref)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "default".to_string());
                    // #45: Scope entity node IDs per tenant so tenants never overwrite each other's entities.
                    let ent_id = format!(
                        "ent::{}::{}::{}",
                        tenant_slug,
                        slugify_ref(&rule.entity_type),
                        slug
                    );
                    let mut ent_meta = doc.metadata.clone();
                    ent_meta.insert(
                        "entity_type".to_string(),
                        serde_json::json!(rule.entity_type),
                    );
                    sub.nodes.push(GraphNode {
                        node_id: ent_id.clone(),
                        kind: GraphNodeKind::Entity,
                        label: label.to_string(),
                        canonical_key: Some(ent_id.clone()),
                        doc_id: Some(doc.id.clone()),
                        summary: Some(rule.entity_type.clone()),
                        metadata: ent_meta,
                    });
                    sub.edges.push(GraphEdge {
                        edge_id: format!("edge::mention::{}::{}", src_id, ent_id),
                        from_id: src_id.clone(),
                        to_id: ent_id,
                        relation: GraphRelation::Mentions,
                        weight: 1.0,
                        doc_id: Some(doc.id.clone()),
                        evidence_chunk_id: Some(chunk.chunk_id.clone()),
                        evidence_snippet: Some(chunk.text.chars().take(120).collect()),
                        metadata: doc.metadata.clone(),
                    });
                }
            }
        }
        Ok(sub)
    }
}

/// Extractor 4 (Model-Agnostic LLM): Uses any caller-provided `Arc<dyn Model>` and
/// configurable `OntologySpec` to extract semantic triples `(subject, relation, object, evidence)`.
/// Degrades gracefully on parse/provider error without breaking document ingestion.
pub struct LlmEntityRelationExtractor {
    model: Arc<dyn Model>,
    ontology: OntologySpec,
    max_chunks: usize,
}

impl LlmEntityRelationExtractor {
    pub fn new(model: Arc<dyn Model>, ontology: OntologySpec) -> Self {
        Self {
            model,
            ontology,
            max_chunks: 16,
        }
    }

    pub fn with_max_chunks(mut self, max_chunks: usize) -> Self {
        self.max_chunks = max_chunks.max(1);
        self
    }
}

#[derive(Deserialize)]
struct LlmTriplePayload {
    #[serde(default)]
    triples: Vec<LlmTripleItem>,
}

#[derive(Deserialize)]
struct LlmTripleItem {
    subject: String,
    #[serde(default)]
    subject_type: Option<String>,
    relation: String,
    object: String,
    #[serde(default)]
    object_type: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
}

#[async_trait]
impl GraphExtractor for LlmEntityRelationExtractor {
    fn name(&self) -> &str {
        "llm_entity_relation"
    }

    async fn extract(
        &self,
        doc: &Document,
        _outline: &DocumentOutline,
        chunks: &[DocumentChunk],
    ) -> Result<GraphSubgraph, RagoError> {
        let mut sub = GraphSubgraph::default();
        let entity_list = self.ontology.entity_types.join(", ");
        let rel_list: Vec<&str> = self
            .ontology
            .relation_types
            .iter()
            .map(GraphRelation::as_str)
            .collect();

        for chunk in chunks.iter().filter(|c| !c.is_parent).take(self.max_chunks) {
            let prompt = format!(
                "Extract knowledge graph triples from the text below.\nAllowed entity types: [{entity_list}]\nAllowed relations: [{}]\nReturn strict JSON: {{\"triples\": [{{\"subject\": \"...\", \"subject_type\": \"...\", \"relation\": \"RELATES_TO\", \"object\": \"...\", \"object_type\": \"...\", \"evidence\": \"...\"}}]}}\n\nText:\n{}",
                rel_list.join(", "),
                chunk.text
            );
            let req = ModelRequest {
                model_id: self.model.model_id().to_string(),
                messages: vec![Message::user(prompt)],
                temperature: Some(0.0),
                max_output_tokens: Some(512),
                ..Default::default()
            };
            let Ok(resp) = self.model.generate(req).await else {
                continue;
            };
            let raw_json = extract_json_object(&resp.text);
            let Ok(parsed) = serde_json::from_str::<LlmTriplePayload>(raw_json) else {
                continue;
            };

            let tenant = doc
                .metadata
                .get("tenant_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("default");
            for (i, triple) in parsed.triples.into_iter().enumerate() {
                if triple.subject.trim().is_empty() || triple.object.trim().is_empty() {
                    continue;
                }
                // S27: Always tenant-scope LLM-extracted entity IDs so distinct tenants never
                // merge or leak shared entity nodes/metadata!
                let s_id = format!("ent::{tenant}::llm::{}", slugify_ref(&triple.subject));
                let o_id = format!("ent::{tenant}::llm::{}", slugify_ref(&triple.object));
                let rel = parse_relation(&triple.relation);

                sub.nodes.push(GraphNode {
                    node_id: s_id.clone(),
                    kind: GraphNodeKind::Entity,
                    label: triple.subject.trim().to_string(),
                    canonical_key: Some(s_id.clone()),
                    doc_id: Some(doc.id.clone()),
                    summary: triple.subject_type,
                    metadata: doc.metadata.clone(),
                });
                sub.nodes.push(GraphNode {
                    node_id: o_id.clone(),
                    kind: GraphNodeKind::Entity,
                    label: triple.object.trim().to_string(),
                    canonical_key: Some(o_id.clone()),
                    doc_id: Some(doc.id.clone()),
                    summary: triple.object_type,
                    metadata: doc.metadata.clone(),
                });
                sub.edges.push(GraphEdge {
                    edge_id: format!(
                        "edge::llm::{}::{}::{}::{}",
                        chunk.chunk_id,
                        s_id,
                        rel.as_str(),
                        i
                    ),
                    from_id: s_id,
                    to_id: o_id,
                    relation: rel,
                    weight: 1.0,
                    doc_id: Some(doc.id.clone()),
                    evidence_chunk_id: Some(chunk.chunk_id.clone()),
                    evidence_snippet: triple.evidence,
                    metadata: doc.metadata.clone(),
                });
            }
        }
        Ok(sub)
    }
}

fn extract_json_object(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let (Some(s), Some(e)) = (trimmed.find('{'), trimmed.rfind('}'))
        && s <= e
    {
        return &trimmed[s..=e];
    }
    trimmed
}

fn parse_relation(raw: &str) -> GraphRelation {
    match raw.trim().to_ascii_uppercase().as_str() {
        "HAS_SECTION" => GraphRelation::HasSection,
        "REFERENCES" => GraphRelation::References,
        "AMENDS" => GraphRelation::Amends,
        "REPLACES" => GraphRelation::Replaces,
        "IMPLEMENTS" => GraphRelation::Implements,
        "MENTIONS" => GraphRelation::Mentions,
        "BELONGS_TO" => GraphRelation::BelongsTo,
        _ => GraphRelation::RelatesTo,
    }
}
