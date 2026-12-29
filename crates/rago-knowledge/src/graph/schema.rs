use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Kind of vertex inside the Dual-Layer Knowledge Graph:
/// - Structural Layer (0 LLM): `Document`, `Section`, `StubTarget`
/// - Semantic Layer (Rule or LLM): `Entity`, `Concept`, `Community`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphNodeKind {
    Document,
    Section,
    Entity,
    Concept,
    Community,
    StubTarget,
}

impl GraphNodeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Section => "section",
            Self::Entity => "entity",
            Self::Concept => "concept",
            Self::Community => "community",
            Self::StubTarget => "stub_target",
        }
    }
}

/// Directed edge semantics supporting legal/technical structural impact and semantic graphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GraphRelation {
    HasSection,
    References,
    Amends,
    Replaces,
    Implements,
    Mentions,
    RelatesTo,
    BelongsTo,
}

impl GraphRelation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HasSection => "HAS_SECTION",
            Self::References => "REFERENCES",
            Self::Amends => "AMENDS",
            Self::Replaces => "REPLACES",
            Self::Implements => "IMPLEMENTS",
            Self::Mentions => "MENTIONS",
            Self::RelatesTo => "RELATES_TO",
            Self::BelongsTo => "BELONGS_TO",
        }
    }
}

/// Vertex in `KnowledgeGraphStore` carrying full ACL metadata for pre-filtered traversal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub node_id: String,
    pub kind: GraphNodeKind,
    pub label: String,
    /// Normalized lookup key used to auto-resolve `StubTarget` nodes across documents
    /// regardless of ingestion order (e.g. `"doc:134/2025/qh15"` or `"sec:134/2025/qh15#dieu-18"`).
    #[serde(default)]
    pub canonical_key: Option<String>,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

/// Directed edge connecting two `GraphNode`s with provenance and ACL metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub edge_id: String,
    pub from_id: String,
    pub to_id: String,
    pub relation: GraphRelation,
    #[serde(default = "default_weight")]
    pub weight: f32,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub evidence_chunk_id: Option<String>,
    #[serde(default)]
    pub evidence_snippet: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

fn default_weight() -> f32 {
    1.0
}

/// Extracted or queried subgraph.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphSubgraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

impl GraphSubgraph {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.edges.is_empty()
    }

    pub fn merge(&mut self, other: GraphSubgraph) {
        for n in other.nodes {
            if !self.nodes.iter().any(|x| x.node_id == n.node_id) {
                self.nodes.push(n);
            }
        }
        for e in other.edges {
            if !self.edges.iter().any(|x| x.edge_id == e.edge_id) {
                self.edges.push(e);
            }
        }
    }

    /// Formats a compact, readable graph context block suitable for LLM prompts.
    pub fn render_compact(&self) -> String {
        if self.nodes.is_empty() && self.edges.is_empty() {
            return String::new();
        }
        let mut by_id: BTreeMap<&str, &GraphNode> = BTreeMap::new();
        for n in &self.nodes {
            by_id.insert(n.node_id.as_str(), n);
        }
        let mut out = String::new();
        for e in &self.edges {
            let from_lbl = by_id
                .get(e.from_id.as_str())
                .map(|n| n.label.as_str())
                .unwrap_or(&e.from_id);
            let to_lbl = by_id
                .get(e.to_id.as_str())
                .map(|n| n.label.as_str())
                .unwrap_or(&e.to_id);
            out.push_str(&format!(
                "- ({from_lbl}) -[{}]-> ({to_lbl})",
                e.relation.as_str()
            ));
            if let Some(ref snippet) = e.evidence_snippet {
                let short: String = snippet.chars().take(120).collect();
                out.push_str(&format!(" | evidence: \"{short}\""));
            }
            out.push('\n');
        }
        if self.edges.is_empty() {
            for n in &self.nodes {
                out.push_str(&format!("- [{}] {}", n.kind.as_str(), n.label));
                if let Some(ref s) = n.summary {
                    out.push_str(&format!(": {s}"));
                }
                out.push('\n');
            }
        }
        out
    }
}

/// Shortest path connecting two authorized nodes in the graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphPath {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

/// Domain-configurable ontology specification used by `LlmEntityRelationExtractor`
/// (never hardcoded to a single domain).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OntologySpec {
    pub entity_types: Vec<String>,
    pub relation_types: Vec<GraphRelation>,
    #[serde(default)]
    pub domain_hint: Option<String>,
}

impl Default for OntologySpec {
    fn default() -> Self {
        Self {
            entity_types: vec![
                "Organization".to_string(),
                "Regulation".to_string(),
                "System".to_string(),
                "Concept".to_string(),
                "Role".to_string(),
            ],
            relation_types: vec![
                GraphRelation::References,
                GraphRelation::Amends,
                GraphRelation::Replaces,
                GraphRelation::Implements,
                GraphRelation::Mentions,
                GraphRelation::RelatesTo,
            ],
            domain_hint: None,
        }
    }
}
