use std::collections::BTreeSet;

use rago_core::{MetadataFilter, RagoError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::graph::schema::{GraphNode, GraphNodeKind, GraphPath, GraphRelation, GraphSubgraph};
use crate::graph::store::KnowledgeGraphStore;

/// Selector for the 4 common Graph KB query strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GraphQueryMode {
    /// Finds documents/sections amending, replacing, implementing, or referencing a target doc/section.
    Impact,
    /// Matches entities/sections from natural language and expands ACL-aware K-hop neighborhood.
    LocalKHop,
    /// Finds the shortest authorized relationship path between two nodes/queries.
    ShortestPath,
    /// Queries high-level `Community` summary nodes for corpus-wide synthesis.
    GlobalCommunity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphQueryRequest {
    pub mode: GraphQueryMode,
    /// Primary natural-language query or node/doc/section identifier.
    pub query: String,
    /// Target identifier/query used by `GraphQueryMode::ShortestPath`.
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default = "default_hops")]
    pub max_hops: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_hops() -> usize {
    2
}

fn default_limit() -> usize {
    30
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraphQueryResult {
    pub mode: String,
    pub seed_nodes: Vec<GraphNode>,
    pub subgraph: GraphSubgraph,
    #[serde(default)]
    pub shortest_path: Option<GraphPath>,
    /// Evidence chunk IDs discovered on traversed edges (for Hybrid+Graph fusion).
    #[serde(default)]
    pub evidence_chunk_ids: Vec<String>,
    pub summary_text: String,
}

/// Strategy 1 (0 LLM): Structural & Legal Impact Query.
/// Given a `doc_id`, `canonical_code`, or `toc_node_id`, discovers all authorized
/// documents/sections that `AMENDS`, `REPLACES`, `IMPLEMENTS`, or `REFERENCES` it.
pub struct StructuralImpactQuery;

impl StructuralImpactQuery {
    pub async fn execute(
        store: &dyn KnowledgeGraphStore,
        target_query: &str,
        max_hops: usize,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<GraphQueryResult, RagoError> {
        let mut seeds = Vec::new();
        if let Some(exact) = store.get_node(target_query, filter).await? {
            seeds.push(exact);
        } else if let Some(exact_doc) = store
            .get_node(&format!("doc::{target_query}"), filter)
            .await?
        {
            seeds.push(exact_doc);
        }
        if seeds.is_empty() {
            seeds = store
                .find_nodes_by_query(
                    target_query,
                    Some(&[GraphNodeKind::Document, GraphNodeKind::Section]),
                    filter,
                    5,
                )
                .await?;
        }
        let seed_ids: Vec<String> = seeds.iter().map(|n| n.node_id.clone()).collect();
        if seed_ids.is_empty() {
            return Ok(GraphQueryResult {
                mode: "impact".to_string(),
                summary_text: "No matching authorized document or section found in graph."
                    .to_string(),
                ..Default::default()
            });
        }

        let impact_rels = [
            GraphRelation::Amends,
            GraphRelation::Replaces,
            GraphRelation::Implements,
            GraphRelation::References,
            GraphRelation::HasSection,
        ];
        let subgraph = store
            .neighbors_k_hop(
                &seed_ids,
                max_hops.clamp(1, 4),
                Some(&impact_rels),
                filter,
                limit,
            )
            .await?;

        let evidence_chunk_ids = collect_evidence_chunks(&subgraph);
        let summary_text = subgraph.render_compact();
        Ok(GraphQueryResult {
            mode: "impact".to_string(),
            seed_nodes: seeds,
            subgraph,
            shortest_path: None,
            evidence_chunk_ids,
            summary_text,
        })
    }
}

/// Strategy 2: Local Entity / Section K-Hop Query (ACL-aware BFS).
pub struct LocalKHopQuery;

impl LocalKHopQuery {
    pub async fn execute(
        store: &dyn KnowledgeGraphStore,
        query: &str,
        max_hops: usize,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<GraphQueryResult, RagoError> {
        let mut seeds = Vec::new();
        if let Some(exact) = store.get_node(query, filter).await? {
            seeds.push(exact);
        }
        if seeds.is_empty() {
            seeds = store.find_nodes_by_query(query, None, filter, 6).await?;
        }
        let seed_ids: Vec<String> = seeds.iter().map(|n| n.node_id.clone()).collect();
        if seed_ids.is_empty() {
            return Ok(GraphQueryResult {
                mode: "local_k_hop".to_string(),
                summary_text: "No matching authorized graph nodes found.".to_string(),
                ..Default::default()
            });
        }
        let subgraph = store
            .neighbors_k_hop(&seed_ids, max_hops.clamp(1, 4), None, filter, limit)
            .await?;
        let evidence_chunk_ids = collect_evidence_chunks(&subgraph);
        let summary_text = subgraph.render_compact();
        Ok(GraphQueryResult {
            mode: "local_k_hop".to_string(),
            seed_nodes: seeds,
            subgraph,
            shortest_path: None,
            evidence_chunk_ids,
            summary_text,
        })
    }
}

/// Strategy 3: ACL-aware Shortest Path Query between two documents, sections, or entities.
pub struct PathFindingQuery;

impl PathFindingQuery {
    pub async fn execute(
        store: &dyn KnowledgeGraphStore,
        from_query: &str,
        to_query: &str,
        max_hops: usize,
        filter: &MetadataFilter,
    ) -> Result<GraphQueryResult, RagoError> {
        let from_node = resolve_single_node(store, from_query, filter).await?;
        let to_node = resolve_single_node(store, to_query, filter).await?;
        let (Some(start), Some(goal)) = (from_node, to_node) else {
            return Ok(GraphQueryResult {
                mode: "shortest_path".to_string(),
                summary_text: "Could not resolve both authorized endpoints in graph.".to_string(),
                ..Default::default()
            });
        };

        let path = store
            .shortest_path(&start.node_id, &goal.node_id, max_hops.clamp(1, 6), filter)
            .await?;
        let subgraph = match &path {
            Some(p) => GraphSubgraph {
                nodes: p.nodes.clone(),
                edges: p.edges.clone(),
            },
            None => GraphSubgraph::default(),
        };
        let evidence_chunk_ids = collect_evidence_chunks(&subgraph);
        let summary_text = if subgraph.is_empty() {
            "No authorized path connects the specified nodes within max_hops.".to_string()
        } else {
            subgraph.render_compact()
        };
        Ok(GraphQueryResult {
            mode: "shortest_path".to_string(),
            seed_nodes: vec![start, goal],
            subgraph,
            shortest_path: path,
            evidence_chunk_ids,
            summary_text,
        })
    }
}

/// Strategy 4: Global Community Summary Query over authorized `GraphNodeKind::Community` nodes.
pub struct GlobalCommunityQuery;

impl GlobalCommunityQuery {
    pub async fn execute(
        store: &dyn KnowledgeGraphStore,
        query: &str,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<GraphQueryResult, RagoError> {
        let communities = store
            .find_nodes_by_query(query, Some(&[GraphNodeKind::Community]), filter, limit)
            .await?;
        let seed_ids: Vec<String> = communities.iter().map(|n| n.node_id.clone()).collect();
        let subgraph = if seed_ids.is_empty() {
            GraphSubgraph::default()
        } else {
            store
                .neighbors_k_hop(
                    &seed_ids,
                    1,
                    Some(&[GraphRelation::BelongsTo]),
                    filter,
                    limit,
                )
                .await?
        };
        let summary_text = if communities.is_empty() {
            "No matching authorized community summaries found.".to_string()
        } else {
            communities
                .iter()
                .map(|c| {
                    format!(
                        "- [Community] {}: {}",
                        c.label,
                        c.summary.as_deref().unwrap_or("(no summary)")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(GraphQueryResult {
            mode: "global_community".to_string(),
            seed_nodes: communities,
            subgraph,
            shortest_path: None,
            evidence_chunk_ids: Vec::new(),
            summary_text,
        })
    }
}

async fn resolve_single_node(
    store: &dyn KnowledgeGraphStore,
    query: &str,
    filter: &MetadataFilter,
) -> Result<Option<GraphNode>, RagoError> {
    if let Some(n) = store.get_node(query, filter).await? {
        return Ok(Some(n));
    }
    if let Some(n) = store.get_node(&format!("doc::{query}"), filter).await? {
        return Ok(Some(n));
    }
    let found = store.find_nodes_by_query(query, None, filter, 1).await?;
    Ok(found.into_iter().next())
}

fn collect_evidence_chunks(subgraph: &GraphSubgraph) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for e in &subgraph.edges {
        if let Some(ref cid) = e.evidence_chunk_id
            && seen.insert(cid.clone())
        {
            out.push(cid.clone());
        }
    }
    out
}
