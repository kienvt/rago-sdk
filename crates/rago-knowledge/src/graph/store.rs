use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::RwLock;

use async_trait::async_trait;
use rago_core::{MetadataFilter, RagoError};
use serde_json::Value;

use crate::graph::schema::{
    GraphEdge, GraphNode, GraphNodeKind, GraphPath, GraphRelation, GraphSubgraph,
};
use crate::store::matches_metadata_filter;

/// Model-agnostic, **ACL-aware** Knowledge Graph storage contract.
/// Every read/traversal method requires `filter: &MetadataFilter` and MUST enforce it
/// on EVERY seed node, intermediate node, and traversed edge (preventing indirect multi-hop leaks).
#[async_trait]
pub trait KnowledgeGraphStore: Send + Sync {
    /// Upserts nodes & edges atomically and auto-resolves any matching `StubTarget` nodes
    /// by `canonical_key` regardless of document ingestion order.
    async fn upsert_subgraph(&self, subgraph: GraphSubgraph) -> Result<(), RagoError>;

    /// ACL-aware K-hop neighborhood expansion (undirected traversal over authorized edges & nodes).
    async fn neighbors_k_hop(
        &self,
        seed_ids: &[String],
        max_hops: usize,
        relations: Option<&[GraphRelation]>,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<GraphSubgraph, RagoError>;

    /// Searches authorized nodes by substring/token overlap against `label`, `canonical_key`, or `summary`.
    async fn find_nodes_by_query(
        &self,
        query: &str,
        kinds: Option<&[GraphNodeKind]>,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<Vec<GraphNode>, RagoError>;

    /// Retrieves a single node if authorized under `filter`.
    async fn get_node(
        &self,
        node_id: &str,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphNode>, RagoError>;

    /// Finds the shortest authorized path between `from_id` and `to_id` up to `max_hops`.
    async fn shortest_path(
        &self,
        from_id: &str,
        to_id: &str,
        max_hops: usize,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphPath>, RagoError>;

    /// Deletes all nodes and edges owned by `doc_id`.
    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError>;

    /// Right-to-Erasure: permanently deletes all nodes & edges belonging to `(tenant_id, subject_id)`.
    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError>;
}

/// Fast, thread-safe in-memory `KnowledgeGraphStore` with automatic `StubTarget` resolution
/// and strict per-hop ACL enforcement.
#[derive(Debug, Default)]
pub struct InMemoryGraphStore {
    inner: RwLock<InMemoryGraphData>,
}

#[derive(Debug, Default)]
struct InMemoryGraphData {
    nodes: BTreeMap<String, GraphNode>,
    /// Multi-source provenance per node (`node_id -> doc_id -> source_metadata`) so shared
    /// entities referenced by multiple documents keep independent ACLs and survive deleting
    /// a single referencing document (#45).
    node_sources: BTreeMap<String, BTreeMap<String, BTreeMap<String, Value>>>,
    edges: BTreeMap<String, GraphEdge>,
}

impl InMemoryGraphData {
    /// S27: Authorizes `node` against `filter` AND projects `doc_id` + `metadata` from the
    /// caller-authorized source document so shared entities NEVER leak metadata of another
    /// tenant or department's source document!
    fn authorize_node(&self, node: &GraphNode, filter: &MetadataFilter) -> Option<GraphNode> {
        if let Some(sources) = self.node_sources.get(&node.node_id)
            && !sources.is_empty()
        {
            for (src_doc_id, src_meta) in sources {
                if matches_metadata_filter(src_meta, filter) {
                    let mut projected = node.clone();
                    projected.doc_id = Some(src_doc_id.clone());
                    projected.metadata = src_meta.clone();
                    return Some(projected);
                }
            }
            return None;
        }
        matches_metadata_filter(&node.metadata, filter).then(|| node.clone())
    }
}

impl InMemoryGraphStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.inner.read().map(|g| g.nodes.len()).unwrap_or(0)
    }

    pub fn edge_count(&self) -> usize {
        self.inner.read().map(|g| g.edges.len()).unwrap_or(0)
    }
}

#[async_trait]
impl KnowledgeGraphStore for InMemoryGraphStore {
    async fn upsert_subgraph(&self, subgraph: GraphSubgraph) -> Result<(), RagoError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;

        // Track ID remappings when a StubTarget matches an already-existing real node or vice versa.
        let mut id_remap: BTreeMap<String, String> = BTreeMap::new();

        for node in subgraph.nodes {
            let norm_key = node.canonical_key.as_deref().map(str::to_lowercase);
            if node.kind == GraphNodeKind::StubTarget {
                // If a real node with the same canonical_key already exists, point to it instead of adding a stub.
                if let Some(ref key) = norm_key
                    && let Some(existing_real_id) = guard.nodes.values().find_map(|n| {
                        (n.kind != GraphNodeKind::StubTarget
                            && n.canonical_key
                                .as_deref()
                                .is_some_and(|k| k.eq_ignore_ascii_case(key)))
                        .then(|| n.node_id.clone())
                    })
                {
                    id_remap.insert(node.node_id, existing_real_id);
                    continue;
                }
                guard.nodes.entry(node.node_id.clone()).or_insert(node);
            } else {
                // Real node: auto-resolve any existing StubTarget with matching canonical_key!
                if let Some(ref key) = norm_key {
                    let matching_stubs: Vec<String> = guard
                        .nodes
                        .values()
                        .filter(|n| {
                            n.kind == GraphNodeKind::StubTarget
                                && n.canonical_key
                                    .as_deref()
                                    .is_some_and(|k| k.eq_ignore_ascii_case(key))
                        })
                        .map(|n| n.node_id.clone())
                        .collect();

                    for stub_id in matching_stubs {
                        guard.nodes.remove(&stub_id);
                        id_remap.insert(stub_id.clone(), node.node_id.clone());
                        // Rewrite existing edges pointing to/from the resolved stub.
                        for edge in guard.edges.values_mut() {
                            if edge.to_id == stub_id {
                                edge.to_id = node.node_id.clone();
                            }
                            if edge.from_id == stub_id {
                                edge.from_id = node.node_id.clone();
                            }
                        }
                    }
                }
                if let Some(ref src_doc_id) = node.doc_id {
                    guard
                        .node_sources
                        .entry(node.node_id.clone())
                        .or_default()
                        .insert(src_doc_id.clone(), node.metadata.clone());
                }
                if node.kind == GraphNodeKind::Entity && guard.nodes.contains_key(&node.node_id) {
                    // #45: Preserve existing canonical Entity node while accumulating its new source ACL!
                    continue;
                }
                guard.nodes.insert(node.node_id.clone(), node);
            }
        }

        for mut edge in subgraph.edges {
            if let Some(mapped) = id_remap.get(&edge.from_id) {
                edge.from_id = mapped.clone();
            }
            if let Some(mapped) = id_remap.get(&edge.to_id) {
                edge.to_id = mapped.clone();
            }
            guard.edges.insert(edge.edge_id.clone(), edge);
        }

        Ok(())
    }

    async fn neighbors_k_hop(
        &self,
        seed_ids: &[String],
        max_hops: usize,
        relations: Option<&[GraphRelation]>,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<GraphSubgraph, RagoError> {
        let guard = self
            .inner
            .read()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;

        let cap = limit.max(1);
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        let mut out_nodes: Vec<GraphNode> = Vec::new();
        let mut out_edges: Vec<GraphEdge> = Vec::new();
        let mut seen_edges: BTreeSet<String> = BTreeSet::new();

        for seed in seed_ids {
            if let Some(node) = guard.nodes.get(seed)
                && let Some(projected) = guard.authorize_node(node, filter)
                && visited.insert(projected.node_id.clone())
            {
                let nid = projected.node_id.clone();
                out_nodes.push(projected);
                queue.push_back((nid, 0));
            }
        }

        while let Some((curr_id, depth)) = queue.pop_front() {
            if depth >= max_hops || out_nodes.len() >= cap {
                continue;
            }
            for edge in guard.edges.values() {
                if let Some(allowed) = relations
                    && !allowed.contains(&edge.relation)
                {
                    continue;
                }
                if !matches_metadata_filter(&edge.metadata, filter) {
                    continue;
                }
                let next_id = if edge.from_id == curr_id {
                    &edge.to_id
                } else if edge.to_id == curr_id {
                    &edge.from_id
                } else {
                    continue;
                };
                let Some(next_node) = guard.nodes.get(next_id) else {
                    continue;
                };
                // STRICT PER-HOP ACL CHECK: never cross or return unauthorized nodes,
                // and project only authorized source metadata (S27)!
                let Some(projected_next) = guard.authorize_node(next_node, filter) else {
                    continue;
                };

                if seen_edges.insert(edge.edge_id.clone()) {
                    out_edges.push(edge.clone());
                }
                if visited.insert(projected_next.node_id.clone()) {
                    let nid = projected_next.node_id.clone();
                    out_nodes.push(projected_next);
                    if out_nodes.len() >= cap {
                        break;
                    }
                    queue.push_back((nid, depth + 1));
                }
            }
        }

        Ok(GraphSubgraph {
            nodes: out_nodes,
            edges: out_edges,
        })
    }

    async fn find_nodes_by_query(
        &self,
        query: &str,
        kinds: Option<&[GraphNodeKind]>,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<Vec<GraphNode>, RagoError> {
        let guard = self
            .inner
            .read()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;
        let q_lower = query.trim().to_lowercase();
        if q_lower.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let q_tokens: Vec<&str> = q_lower
            .split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-')
            .filter(|t| is_significant_query_token(t))
            .collect();

        let mut scored: Vec<(f32, GraphNode)> = Vec::new();
        for node in guard.nodes.values() {
            if let Some(allowed) = kinds
                && !allowed.contains(&node.kind)
            {
                continue;
            }
            let Some(projected) = guard.authorize_node(node, filter) else {
                continue;
            };
            let score = score_node_match(&projected, &q_lower, &q_tokens);
            if score > 0.0 {
                scored.push((score, projected));
            }
        }

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored.into_iter().take(limit).map(|(_, n)| n).collect())
    }

    async fn get_node(
        &self,
        node_id: &str,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphNode>, RagoError> {
        let guard = self
            .inner
            .read()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;
        Ok(guard
            .nodes
            .get(node_id)
            .and_then(|n| guard.authorize_node(n, filter)))
    }

    async fn shortest_path(
        &self,
        from_id: &str,
        to_id: &str,
        max_hops: usize,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphPath>, RagoError> {
        let guard = self
            .inner
            .read()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;

        let Some(start) = guard.nodes.get(from_id) else {
            return Ok(None);
        };
        let Some(goal) = guard.nodes.get(to_id) else {
            return Ok(None);
        };
        if !matches_metadata_filter(&start.metadata, filter)
            || !matches_metadata_filter(&goal.metadata, filter)
        {
            return Ok(None);
        }
        if from_id == to_id {
            return Ok(Some(GraphPath {
                nodes: vec![start.clone()],
                edges: Vec::new(),
            }));
        }

        let mut visited: BTreeSet<String> = BTreeSet::from([from_id.to_string()]);
        let mut parent: BTreeMap<String, (String, GraphEdge)> = BTreeMap::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::from([(from_id.to_string(), 0)]);

        while let Some((curr, depth)) = queue.pop_front() {
            if depth >= max_hops {
                continue;
            }
            for edge in guard.edges.values() {
                if !matches_metadata_filter(&edge.metadata, filter) {
                    continue;
                }
                let next_id = if edge.from_id == curr {
                    &edge.to_id
                } else if edge.to_id == curr {
                    &edge.from_id
                } else {
                    continue;
                };
                let Some(next_node) = guard.nodes.get(next_id) else {
                    continue;
                };
                if !matches_metadata_filter(&next_node.metadata, filter) {
                    continue;
                }
                if visited.insert(next_node.node_id.clone()) {
                    parent.insert(next_node.node_id.clone(), (curr.clone(), edge.clone()));
                    if next_node.node_id == to_id {
                        let mut path_nodes = vec![next_node.clone()];
                        let mut path_edges = Vec::new();
                        let mut cur_back = to_id.to_string();
                        while let Some((prev, e)) = parent.get(&cur_back) {
                            path_edges.push(e.clone());
                            if let Some(pn) = guard.nodes.get(prev) {
                                path_nodes.push(pn.clone());
                            }
                            cur_back = prev.clone();
                        }
                        path_nodes.reverse();
                        path_edges.reverse();
                        return Ok(Some(GraphPath {
                            nodes: path_nodes,
                            edges: path_edges,
                        }));
                    }
                    queue.push_back((next_node.node_id.clone(), depth + 1));
                }
            }
        }
        Ok(None)
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;
        let n_before = guard.nodes.len();
        let e_before = guard.edges.len();

        // #45: Remove only this document's source link from multi-source nodes;
        // delete a node only when zero referencing sources remain!
        let mut keep_shared: BTreeSet<String> = BTreeSet::new();
        for (node_id, sources) in guard.node_sources.iter_mut() {
            sources.remove(doc_id);
            if !sources.is_empty() {
                keep_shared.insert(node_id.clone());
            }
        }
        guard.node_sources.retain(|_, s| !s.is_empty());

        guard.nodes.retain(|id, n| {
            if keep_shared.contains(id) {
                true
            } else {
                n.doc_id.as_deref() != Some(doc_id)
            }
        });
        guard
            .edges
            .retain(|_, e| e.doc_id.as_deref() != Some(doc_id));
        Ok(((n_before - guard.nodes.len()) + (e_before - guard.edges.len())) as u64)
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| RagoError::Storage("graph store lock poisoned".to_string()))?;
        let n_before = guard.nodes.len();
        let e_before = guard.edges.len();
        let mut removed_nodes: BTreeSet<String> = BTreeSet::new();
        guard.nodes.retain(|id, n| {
            let hit = matches_subject(&n.metadata, tenant_id, subject_id);
            if hit {
                removed_nodes.insert(id.clone());
            }
            !hit
        });
        guard.edges.retain(|_, e| {
            !matches_subject(&e.metadata, tenant_id, subject_id)
                && !removed_nodes.contains(&e.from_id)
                && !removed_nodes.contains(&e.to_id)
        });
        Ok(((n_before - guard.nodes.len()) + (e_before - guard.edges.len())) as u64)
    }
}

fn is_significant_query_token(tok: &str) -> bool {
    let char_len = tok.chars().count();
    if char_len >= 3 {
        return true;
    }
    // Keep short legal/numeric codes (e.g. "91", "15", "q1") while rejecting 2-char noise words.
    char_len >= 2 && tok.chars().any(|c| c.is_ascii_digit() || c == '/')
}

fn contains_token_boundary(haystack: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    haystack
        .split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-')
        .any(|part| part == token || (token.chars().count() >= 4 && part.starts_with(token)))
}

fn score_node_match(node: &GraphNode, q_lower: &str, q_tokens: &[&str]) -> f32 {
    let label_l = node.label.to_lowercase();
    let key_l = node
        .canonical_key
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let summary_l = node.summary.as_deref().unwrap_or_default().to_lowercase();

    let mut score = 0.0f32;
    if label_l == q_lower || (!key_l.is_empty() && key_l == q_lower) {
        score += 10.0;
    } else if (!key_l.is_empty() && key_l.contains(q_lower) && q_lower.chars().count() >= 3)
        || (label_l.contains(q_lower) && q_lower.chars().count() >= 3)
        || (q_lower.contains(&label_l) && label_l.chars().count() >= 4)
    {
        score += 6.0;
    }
    if !summary_l.is_empty() && q_lower.chars().count() >= 4 && summary_l.contains(q_lower) {
        score += 3.0;
    }
    for &tok in q_tokens {
        if !key_l.is_empty() && contains_token_boundary(&key_l, tok) {
            score += 3.0;
        }
        if contains_token_boundary(&label_l, tok) {
            score += 2.0;
        }
        if contains_token_boundary(&summary_l, tok) {
            score += 1.0;
        }
    }
    score
}

fn matches_subject(metadata: &BTreeMap<String, Value>, tenant_id: &str, subject_id: &str) -> bool {
    let t = metadata
        .get("tenant_id")
        .is_some_and(|v| val_eq(v, tenant_id));
    let s = metadata
        .get("subject_id")
        .is_some_and(|v| val_eq(v, subject_id));
    t && s
}

fn val_eq(v: &Value, expected: &str) -> bool {
    match v {
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        Value::Bool(b) => b.to_string() == expected,
        _ => false,
    }
}

// ============================================================================
// SQLite Graph Store (Recursive CTE + Shared Single-File SQLite with Hybrid KB)
// ============================================================================

#[cfg(feature = "sqlite")]
mod sqlite_graph {
    use super::*;
    use crate::sqlite_store::{SqliteBind, compile_sqlite_filter};
    use sqlx::{AssertSqlSafe, Row, SqlitePool};

    /// SQLite-backed `KnowledgeGraphStore` using `kg_nodes` & `kg_edges` tables and
    /// **ACL-aware SQL Recursive CTEs** on the same SQLite pool as `SqliteHybridStore`.
    #[derive(Clone)]
    pub struct SqliteGraphStore {
        pool: SqlitePool,
    }

    impl SqliteGraphStore {
        pub async fn from_pool(pool: SqlitePool) -> Result<Self, RagoError> {
            let store = Self { pool };
            store.ensure_schema().await?;
            Ok(store)
        }

        pub async fn ensure_schema(&self) -> Result<(), RagoError> {
            let stmts = [
                "CREATE TABLE IF NOT EXISTS kg_nodes (
                    node_id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    label TEXT NOT NULL,
                    label_lower TEXT NOT NULL DEFAULT '',
                    search_text TEXT NOT NULL DEFAULT '',
                    canonical_key TEXT,
                    doc_id TEXT,
                    summary TEXT,
                    tenant_id TEXT,
                    subject_id TEXT,
                    metadata_json TEXT NOT NULL DEFAULT '{}'
                )",
                "CREATE INDEX IF NOT EXISTS idx_kg_nodes_canon ON kg_nodes(canonical_key)",
                "CREATE INDEX IF NOT EXISTS idx_kg_nodes_label ON kg_nodes(label)",
                "CREATE INDEX IF NOT EXISTS idx_kg_nodes_doc ON kg_nodes(doc_id)",
                "CREATE INDEX IF NOT EXISTS idx_kg_nodes_subject ON kg_nodes(tenant_id, subject_id)",
                "CREATE TABLE IF NOT EXISTS kg_node_sources (
                    node_id TEXT NOT NULL,
                    doc_id TEXT NOT NULL,
                    tenant_id TEXT,
                    subject_id TEXT,
                    metadata_json TEXT NOT NULL DEFAULT '{}',
                    PRIMARY KEY (node_id, doc_id)
                )",
                "CREATE INDEX IF NOT EXISTS idx_kg_node_sources_doc ON kg_node_sources(doc_id)",
                "CREATE INDEX IF NOT EXISTS idx_kg_node_sources_subject ON kg_node_sources(tenant_id, subject_id)",
                "CREATE TABLE IF NOT EXISTS kg_edges (
                    edge_id TEXT PRIMARY KEY,
                    from_id TEXT NOT NULL,
                    to_id TEXT NOT NULL,
                    relation TEXT NOT NULL,
                    weight REAL NOT NULL DEFAULT 1.0,
                    doc_id TEXT,
                    evidence_chunk_id TEXT,
                    evidence_snippet TEXT,
                    tenant_id TEXT,
                    subject_id TEXT,
                    metadata_json TEXT NOT NULL DEFAULT '{}'
                )",
                "CREATE INDEX IF NOT EXISTS idx_kg_edges_from ON kg_edges(from_id)",
                "CREATE INDEX IF NOT EXISTS idx_kg_edges_to ON kg_edges(to_id)",
                "CREATE INDEX IF NOT EXISTS idx_kg_edges_doc ON kg_edges(doc_id)",
                "CREATE INDEX IF NOT EXISTS idx_kg_edges_subject ON kg_edges(tenant_id, subject_id)",
            ];
            for sql in stmts {
                sqlx::query(sql)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| RagoError::Storage(format!("sqlite graph schema failed: {e}")))?;
            }
            // Idempotent Unicode search column migrations for existing databases (#62, #64).
            for alter in [
                "ALTER TABLE kg_nodes ADD COLUMN label_lower TEXT NOT NULL DEFAULT ''",
                "ALTER TABLE kg_nodes ADD COLUMN search_text TEXT NOT NULL DEFAULT ''",
            ] {
                let _ = sqlx::query(alter).execute(&self.pool).await;
            }
            let _ = sqlx::query(
                "CREATE INDEX IF NOT EXISTS idx_kg_nodes_label_lower ON kg_nodes(label_lower)",
            )
            .execute(&self.pool)
            .await;

            // #72: Backfill `label_lower` and `search_text` using Rust Unicode `.to_lowercase()`
            // for pre-existing databases upgraded before Unicode search columns existed!
            let legacy_rows = sqlx::query(
                "SELECT node_id, label, canonical_key, summary FROM kg_nodes WHERE search_text = '' OR label_lower = ''",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(format!("sqlite graph backfill scan failed: {e}")))?;
            for row in legacy_rows {
                let node_id: String = row
                    .try_get("node_id")
                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                let label: String = row
                    .try_get("label")
                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                let canonical_key: Option<String> = row.try_get("canonical_key").ok().flatten();
                let summary: Option<String> = row.try_get("summary").ok().flatten();
                let label_lower = label.to_lowercase();
                let mut search_parts = vec![label_lower.clone()];
                if let Some(ref k) = canonical_key {
                    search_parts.push(k.to_lowercase());
                }
                if let Some(ref s) = summary {
                    search_parts.push(s.to_lowercase());
                }
                let search_text = search_parts.join(" ");
                sqlx::query(
                    "UPDATE kg_nodes SET label_lower = ?1, search_text = ?2 WHERE node_id = ?3",
                )
                .bind(&label_lower)
                .bind(&search_text)
                .bind(&node_id)
                .execute(&self.pool)
                .await
                .map_err(|e| {
                    RagoError::Storage(format!("sqlite graph backfill update failed: {e}"))
                })?;
            }
            // Also backfill `kg_node_sources` from legacy `kg_nodes` rows that predate `kg_node_sources`.
            let _ = sqlx::query(
                "INSERT INTO kg_node_sources (node_id, doc_id, tenant_id, subject_id, metadata_json)
                 SELECT node_id, doc_id, tenant_id, subject_id, metadata_json
                 FROM kg_nodes
                 WHERE doc_id IS NOT NULL AND doc_id <> ''
                 ON CONFLICT(node_id, doc_id) DO NOTHING",
            )
            .execute(&self.pool)
            .await;
            Ok(())
        }
    }

    #[async_trait]
    impl KnowledgeGraphStore for SqliteGraphStore {
        async fn upsert_subgraph(&self, subgraph: GraphSubgraph) -> Result<(), RagoError> {
            let mut tx =
                self.pool.begin().await.map_err(|e| {
                    RagoError::Storage(format!("sqlite graph tx begin failed: {e}"))
                })?;

            let mut id_remap: BTreeMap<String, String> = BTreeMap::new();

            for node in subgraph.nodes {
                let tenant_id = node.metadata.get("tenant_id").and_then(val_opt_str);
                let subject_id = node.metadata.get("subject_id").and_then(val_opt_str);
                let meta_json = serde_json::to_string(&node.metadata)?;
                let label_lower = node.label.to_lowercase();
                let search_text = format!(
                    "{} {} {}",
                    label_lower,
                    node.canonical_key.as_deref().unwrap_or("").to_lowercase(),
                    node.summary.as_deref().unwrap_or("").to_lowercase()
                );

                if node.kind == GraphNodeKind::StubTarget {
                    if let Some(ref key) = node.canonical_key {
                        let existing: Option<String> = sqlx::query_scalar(
                            "SELECT node_id FROM kg_nodes WHERE kind != 'stub_target' AND LOWER(canonical_key) = LOWER(?1) LIMIT 1",
                        )
                        .bind(key)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                        if let Some(real_id) = existing {
                            id_remap.insert(node.node_id, real_id);
                            continue;
                        }
                    }
                    sqlx::query(
                        "INSERT OR IGNORE INTO kg_nodes (node_id, kind, label, label_lower, search_text, canonical_key, doc_id, summary, tenant_id, subject_id, metadata_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    )
                    .bind(&node.node_id)
                    .bind(node.kind.as_str())
                    .bind(&node.label)
                    .bind(&label_lower)
                    .bind(&search_text)
                    .bind(&node.canonical_key)
                    .bind(&node.doc_id)
                    .bind(&node.summary)
                    .bind(&tenant_id)
                    .bind(&subject_id)
                    .bind(&meta_json)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| RagoError::Storage(format!("sqlite stub node insert failed: {e}")))?;
                } else {
                    if let Some(ref key) = node.canonical_key {
                        let stub_rows = sqlx::query(
                            "SELECT node_id FROM kg_nodes WHERE kind = 'stub_target' AND LOWER(canonical_key) = LOWER(?1)",
                        )
                        .bind(key)
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;

                        for row in stub_rows {
                            if let Ok(stub_id) = row.try_get::<String, _>("node_id") {
                                id_remap.insert(stub_id.clone(), node.node_id.clone());
                                sqlx::query("UPDATE kg_edges SET to_id = ?1 WHERE to_id = ?2")
                                    .bind(&node.node_id)
                                    .bind(&stub_id)
                                    .execute(&mut *tx)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                                sqlx::query("UPDATE kg_edges SET from_id = ?1 WHERE from_id = ?2")
                                    .bind(&node.node_id)
                                    .bind(&stub_id)
                                    .execute(&mut *tx)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                                sqlx::query("DELETE FROM kg_nodes WHERE node_id = ?1")
                                    .bind(&stub_id)
                                    .execute(&mut *tx)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                            }
                        }
                    }

                    if let Some(ref src_doc_id) = node.doc_id {
                        sqlx::query(
                            "INSERT INTO kg_node_sources (node_id, doc_id, tenant_id, subject_id, metadata_json)
                             VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT(node_id, doc_id) DO UPDATE SET
                                tenant_id = excluded.tenant_id,
                                subject_id = excluded.subject_id,
                                metadata_json = excluded.metadata_json",
                        )
                        .bind(&node.node_id)
                        .bind(src_doc_id)
                        .bind(&tenant_id)
                        .bind(&subject_id)
                        .bind(&meta_json)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| RagoError::Storage(format!("sqlite node source upsert failed: {e}")))?;
                    }

                    if node.kind == GraphNodeKind::Entity {
                        sqlx::query(
                            "INSERT INTO kg_nodes (node_id, kind, label, label_lower, search_text, canonical_key, doc_id, summary, tenant_id, subject_id, metadata_json)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                             ON CONFLICT(node_id) DO UPDATE SET
                                label_lower = CASE WHEN kg_nodes.label_lower = '' THEN excluded.label_lower ELSE kg_nodes.label_lower END,
                                search_text = CASE WHEN kg_nodes.search_text = '' THEN excluded.search_text ELSE kg_nodes.search_text END",
                        )
                        .bind(&node.node_id)
                        .bind(node.kind.as_str())
                        .bind(&node.label)
                        .bind(&label_lower)
                        .bind(&search_text)
                        .bind(&node.canonical_key)
                        .bind(&node.doc_id)
                        .bind(&node.summary)
                        .bind(&tenant_id)
                        .bind(&subject_id)
                        .bind(&meta_json)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| RagoError::Storage(format!("sqlite entity node upsert failed: {e}")))?;
                    } else {
                        sqlx::query(
                            "INSERT INTO kg_nodes (node_id, kind, label, label_lower, search_text, canonical_key, doc_id, summary, tenant_id, subject_id, metadata_json)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                             ON CONFLICT(node_id) DO UPDATE SET
                                kind = excluded.kind,
                                label = excluded.label,
                                label_lower = excluded.label_lower,
                                search_text = excluded.search_text,
                                canonical_key = excluded.canonical_key,
                                doc_id = excluded.doc_id,
                                summary = excluded.summary,
                                tenant_id = excluded.tenant_id,
                                subject_id = excluded.subject_id,
                                metadata_json = excluded.metadata_json",
                        )
                        .bind(&node.node_id)
                        .bind(node.kind.as_str())
                        .bind(&node.label)
                        .bind(&label_lower)
                        .bind(&search_text)
                        .bind(&node.canonical_key)
                        .bind(&node.doc_id)
                        .bind(&node.summary)
                        .bind(&tenant_id)
                        .bind(&subject_id)
                        .bind(&meta_json)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| RagoError::Storage(format!("sqlite node upsert failed: {e}")))?;
                    }
                }
            }

            for mut edge in subgraph.edges {
                if let Some(mapped) = id_remap.get(&edge.from_id) {
                    edge.from_id = mapped.clone();
                }
                if let Some(mapped) = id_remap.get(&edge.to_id) {
                    edge.to_id = mapped.clone();
                }
                let tenant_id = edge.metadata.get("tenant_id").and_then(val_opt_str);
                let subject_id = edge.metadata.get("subject_id").and_then(val_opt_str);
                let meta_json = serde_json::to_string(&edge.metadata)?;

                sqlx::query(
                    "INSERT INTO kg_edges (edge_id, from_id, to_id, relation, weight, doc_id, evidence_chunk_id, evidence_snippet, tenant_id, subject_id, metadata_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(edge_id) DO UPDATE SET
                        from_id = excluded.from_id,
                        to_id = excluded.to_id,
                        relation = excluded.relation,
                        weight = excluded.weight,
                        doc_id = excluded.doc_id,
                        evidence_chunk_id = excluded.evidence_chunk_id,
                        evidence_snippet = excluded.evidence_snippet,
                        tenant_id = excluded.tenant_id,
                        subject_id = excluded.subject_id,
                        metadata_json = excluded.metadata_json",
                )
                .bind(&edge.edge_id)
                .bind(&edge.from_id)
                .bind(&edge.to_id)
                .bind(edge.relation.as_str())
                .bind(f64::from(edge.weight))
                .bind(&edge.doc_id)
                .bind(&edge.evidence_chunk_id)
                .bind(&edge.evidence_snippet)
                .bind(&tenant_id)
                .bind(&subject_id)
                .bind(&meta_json)
                .execute(&mut *tx)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite edge upsert failed: {e}")))?;
            }

            tx.commit()
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite graph tx commit failed: {e}")))?;
            Ok(())
        }

        async fn neighbors_k_hop(
            &self,
            seed_ids: &[String],
            max_hops: usize,
            relations: Option<&[GraphRelation]>,
            filter: &MetadataFilter,
            limit: usize,
        ) -> Result<GraphSubgraph, RagoError> {
            if seed_ids.is_empty() || limit == 0 {
                return Ok(GraphSubgraph::default());
            }

            // Build ACL-aware SQL Recursive CTE enforcing MetadataFilter at EVERY hop!
            let mut next_idx = 1usize;
            let mut bindings: Vec<SqliteBind> = Vec::new();

            let mut seed_ph = Vec::with_capacity(seed_ids.len());
            for sid in seed_ids {
                seed_ph.push(format!("?{next_idx}"));
                bindings.push(SqliteBind::Text(sid.clone()));
                next_idx += 1;
            }

            // S26: Multi-source ACL predicate: whenever `kg_node_sources` has rows for a node,
            // access MUST be authorized strictly by those live sources (never stale `kg_nodes.metadata_json`).
            let (seed_node_sql, seed_node_binds) =
                compile_sqlite_filter(filter, "n.metadata_json", next_idx)?;
            next_idx += seed_node_binds.len();
            bindings.extend(seed_node_binds);
            let (seed_src_sql, seed_src_binds) =
                compile_sqlite_filter(filter, "s.metadata_json", next_idx)?;
            next_idx += seed_src_binds.len();
            bindings.extend(seed_src_binds);
            let seed_acl_sql = format!(
                "(CASE WHEN EXISTS (SELECT 1 FROM kg_node_sources s0 WHERE s0.node_id = n.node_id) \
                  THEN EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = n.node_id AND ({seed_src_sql})) \
                  ELSE ({seed_node_sql}) END)"
            );

            let (edge_acl_sql, edge_acl_binds) =
                compile_sqlite_filter(filter, "e.metadata_json", next_idx)?;
            next_idx += edge_acl_binds.len();
            bindings.extend(edge_acl_binds);

            let (next_node_sql, next_node_binds) =
                compile_sqlite_filter(filter, "n2.metadata_json", next_idx)?;
            next_idx += next_node_binds.len();
            bindings.extend(next_node_binds);
            let (next_src_sql, next_src_binds) =
                compile_sqlite_filter(filter, "s2.metadata_json", next_idx)?;
            next_idx += next_src_binds.len();
            bindings.extend(next_src_binds);
            let next_acl_sql = format!(
                "(CASE WHEN EXISTS (SELECT 1 FROM kg_node_sources s0 WHERE s0.node_id = n2.node_id) \
                  THEN EXISTS (SELECT 1 FROM kg_node_sources s2 WHERE s2.node_id = n2.node_id AND ({next_src_sql})) \
                  ELSE ({next_node_sql}) END)"
            );

            let rel_clause = if let Some(rels) = relations {
                if rels.is_empty() {
                    " AND 0 = 1".to_string()
                } else {
                    let mut rph = Vec::with_capacity(rels.len());
                    for r in rels {
                        rph.push(format!("?{next_idx}"));
                        bindings.push(SqliteBind::Text(r.as_str().to_string()));
                        next_idx += 1;
                    }
                    format!(" AND e.relation IN ({})", rph.join(", "))
                }
            } else {
                String::new()
            };

            let max_hops_idx = next_idx;
            bindings.push(SqliteBind::Int(max_hops as i64));
            next_idx += 1;

            let limit_idx = next_idx;
            bindings.push(SqliteBind::Int(limit as i64));

            let sql = format!(
                "WITH RECURSIVE walk(node_id, depth) AS (
                    SELECT n.node_id, 0
                    FROM kg_nodes n
                    WHERE n.node_id IN ({seeds}) AND ({seed_acl})
                    UNION
                    SELECT CASE WHEN e.from_id = w.node_id THEN e.to_id ELSE e.from_id END, w.depth + 1
                    FROM walk w
                    JOIN kg_edges e ON (e.from_id = w.node_id OR e.to_id = w.node_id)
                    JOIN kg_nodes n2 ON n2.node_id = (CASE WHEN e.from_id = w.node_id THEN e.to_id ELSE e.from_id END)
                    WHERE w.depth < ?{max_hops_idx}
                      AND ({edge_acl})
                      AND ({next_acl})
                      {rel_clause}
                )
                SELECT DISTINCT n.node_id, n.kind, n.label, n.canonical_key, n.doc_id, n.summary, n.metadata_json
                FROM walk w
                JOIN kg_nodes n ON n.node_id = w.node_id
                LIMIT ?{limit_idx}",
                seeds = seed_ph.join(", "),
                seed_acl = seed_acl_sql,
                edge_acl = edge_acl_sql,
                next_acl = next_acl_sql,
            );

            let mut q = sqlx::query(AssertSqlSafe(sql));
            for b in bindings {
                q = match b {
                    SqliteBind::Text(s) => q.bind(s),
                    SqliteBind::Int(i) => q.bind(i),
                };
            }
            let node_rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite recursive cte failed: {e}")))?;

            let mut nodes = Vec::with_capacity(node_rows.len());
            let mut node_id_set = BTreeSet::new();
            for row in node_rows {
                let mut node = parse_sqlite_node(&row)?;
                if project_sqlite_authorized_source(&self.pool, &mut node, filter).await?
                    && node_id_set.insert(node.node_id.clone())
                {
                    nodes.push(node);
                }
            }

            if nodes.is_empty() {
                return Ok(GraphSubgraph::default());
            }

            // Fetch authorized edges connecting the discovered authorized nodes.
            let mut e_idx = 1usize;
            let mut e_binds = Vec::new();
            let mut id_ph_1 = Vec::with_capacity(nodes.len());
            for n in &nodes {
                id_ph_1.push(format!("?{e_idx}"));
                e_binds.push(SqliteBind::Text(n.node_id.clone()));
                e_idx += 1;
            }
            let mut id_ph_2 = Vec::with_capacity(nodes.len());
            for n in &nodes {
                id_ph_2.push(format!("?{e_idx}"));
                e_binds.push(SqliteBind::Text(n.node_id.clone()));
                e_idx += 1;
            }
            let (e_acl_sql, e_acl_binds) = compile_sqlite_filter(filter, "metadata_json", e_idx)?;
            e_binds.extend(e_acl_binds);

            let edge_sql = format!(
                "SELECT edge_id, from_id, to_id, relation, weight, doc_id, evidence_chunk_id, evidence_snippet, metadata_json
                 FROM kg_edges
                 WHERE from_id IN ({}) AND to_id IN ({}) AND ({})",
                id_ph_1.join(", "),
                id_ph_2.join(", "),
                e_acl_sql
            );
            let mut eq = sqlx::query(AssertSqlSafe(edge_sql));
            for b in e_binds {
                eq = match b {
                    SqliteBind::Text(s) => eq.bind(s),
                    SqliteBind::Int(i) => eq.bind(i),
                };
            }
            let edge_rows = eq
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite edge fetch failed: {e}")))?;

            let mut edges = Vec::new();
            for row in edge_rows {
                let edge = parse_sqlite_edge(&row)?;
                if let Some(allowed) = relations
                    && !allowed.contains(&edge.relation)
                {
                    continue;
                }
                if matches_metadata_filter(&edge.metadata, filter) {
                    edges.push(edge);
                }
            }

            Ok(GraphSubgraph { nodes, edges })
        }

        async fn find_nodes_by_query(
            &self,
            query: &str,
            kinds: Option<&[GraphNodeKind]>,
            filter: &MetadataFilter,
            limit: usize,
        ) -> Result<Vec<GraphNode>, RagoError> {
            let q_lower = query.trim().to_lowercase();
            if q_lower.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            let q_tokens: Vec<&str> = q_lower
                .split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-')
                .filter(|t| is_significant_query_token(t))
                .collect();

            // #44, #45, S26 & #64:
            // - Strict multi-source ACL: when `kg_node_sources` exists for a node, ONLY live
            //   source metadata authorizes access (stale `kg_nodes.metadata_json` is ignored — S26).
            // - Unicode-safe Vietnamese case-insensitive search via Rust-lowercased `label_lower`
            //   and `search_text` columns (fixing SQLite ASCII-only `LOWER()` — #64).
            // - Rank exact/prefix matches in SQL BEFORE applying `LIMIT` so exact matches are
            //   never truncated behind hundreds of fuzzy matches (#64).
            let (acl_node_sql, acl_node_binds) =
                compile_sqlite_filter(filter, "kg_nodes.metadata_json", 1)?;
            let next_after_node = acl_node_binds.len() + 1;
            let (acl_src_sql, acl_src_binds) =
                compile_sqlite_filter(filter, "s.metadata_json", next_after_node)?;
            let mut next_param = next_after_node + acl_src_binds.len();

            let mut like_terms: Vec<String> = Vec::new();
            let mut like_clauses: Vec<String> = Vec::new();
            for tok in q_tokens.iter().take(6) {
                let p = next_param;
                next_param += 1;
                like_terms.push(format!("%{tok}%"));
                like_clauses.push(format!(
                    "(kg_nodes.search_text LIKE ?{p} OR (kg_nodes.search_text = '' AND (LOWER(kg_nodes.label) LIKE ?{p} OR LOWER(COALESCE(kg_nodes.canonical_key, '')) LIKE ?{p} OR LOWER(COALESCE(kg_nodes.summary, '')) LIKE ?{p})))"
                ));
            }
            if like_clauses.is_empty() {
                let p = next_param;
                next_param += 1;
                like_terms.push(format!("%{q_lower}%"));
                like_clauses.push(format!(
                    "(kg_nodes.search_text LIKE ?{p} OR (kg_nodes.search_text = '' AND (LOWER(kg_nodes.label) LIKE ?{p} OR LOWER(COALESCE(kg_nodes.canonical_key, '')) LIKE ?{p})))"
                ));
            }
            let exact_param = next_param;
            next_param += 1;
            let prefix_param = next_param;
            next_param += 1;
            let full_contains_param = next_param;
            next_param += 1;
            let candidate_cap = i64::try_from((limit * 16).max(256)).unwrap_or(512);
            let limit_param = next_param;
            let sql = format!(
                "SELECT kg_nodes.node_id, kg_nodes.kind, kg_nodes.label, kg_nodes.canonical_key,
                        kg_nodes.doc_id, kg_nodes.summary, kg_nodes.metadata_json
                 FROM kg_nodes
                 WHERE (
                     CASE
                         WHEN EXISTS (SELECT 1 FROM kg_node_sources s0 WHERE s0.node_id = kg_nodes.node_id)
                         THEN EXISTS (
                             SELECT 1 FROM kg_node_sources s
                             WHERE s.node_id = kg_nodes.node_id AND ({acl_src_sql})
                         )
                         ELSE ({acl_node_sql})
                     END
                 )
                 AND ({})
                 ORDER BY
                     CASE
                         WHEN kg_nodes.label_lower = ?{exact_param} THEN 0
                         WHEN kg_nodes.label_lower LIKE ?{prefix_param} THEN 1
                         WHEN kg_nodes.search_text LIKE ?{full_contains_param} THEN 2
                         ELSE 3
                     END,
                     LENGTH(kg_nodes.label) ASC
                 LIMIT ?{limit_param}",
                like_clauses.join(" OR ")
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for b in acl_node_binds.into_iter().chain(acl_src_binds) {
                q = match b {
                    SqliteBind::Text(s) => q.bind(s),
                    SqliteBind::Int(i) => q.bind(i),
                };
            }
            for term in like_terms {
                q = q.bind(term);
            }
            q = q
                .bind(q_lower.clone())
                .bind(format!("{q_lower}%"))
                .bind(format!("%{q_lower}%"))
                .bind(candidate_cap);

            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("sqlite graph search failed: {e}")))?;

            let mut scored = Vec::new();
            for row in rows {
                let mut node = parse_sqlite_node(&row)?;
                if let Some(allowed) = kinds
                    && !allowed.contains(&node.kind)
                {
                    continue;
                }
                if !project_sqlite_authorized_source(&self.pool, &mut node, filter).await? {
                    continue;
                }
                let score = score_node_match(&node, &q_lower, &q_tokens);
                if score > 0.0 {
                    scored.push((score, node));
                }
            }
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            Ok(scored.into_iter().take(limit).map(|(_, n)| n).collect())
        }

        async fn get_node(
            &self,
            node_id: &str,
            filter: &MetadataFilter,
        ) -> Result<Option<GraphNode>, RagoError> {
            let (acl_node_sql, acl_node_binds) =
                compile_sqlite_filter(filter, "kg_nodes.metadata_json", 2)?;
            let next_after = acl_node_binds.len() + 2;
            let (acl_src_sql, acl_src_binds) =
                compile_sqlite_filter(filter, "s.metadata_json", next_after)?;
            let sql = format!(
                "SELECT kg_nodes.node_id, kg_nodes.kind, kg_nodes.label, kg_nodes.canonical_key,
                        kg_nodes.doc_id, kg_nodes.summary, kg_nodes.metadata_json
                 FROM kg_nodes
                 WHERE kg_nodes.node_id = ?1
                   AND (
                       CASE
                           WHEN EXISTS (SELECT 1 FROM kg_node_sources s0 WHERE s0.node_id = kg_nodes.node_id)
                           THEN EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = kg_nodes.node_id AND ({acl_src_sql}))
                           ELSE ({acl_node_sql})
                       END
                   )"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql)).bind(node_id);
            for b in acl_node_binds.into_iter().chain(acl_src_binds) {
                q = match b {
                    SqliteBind::Text(s) => q.bind(s),
                    SqliteBind::Int(i) => q.bind(i),
                };
            }
            let Some(row) = q
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
            else {
                return Ok(None);
            };
            let mut node = parse_sqlite_node(&row)?;
            if project_sqlite_authorized_source(&self.pool, &mut node, filter).await? {
                Ok(Some(node))
            } else {
                Ok(None)
            }
        }

        async fn shortest_path(
            &self,
            from_id: &str,
            to_id: &str,
            max_hops: usize,
            filter: &MetadataFilter,
        ) -> Result<Option<GraphPath>, RagoError> {
            // Pull the ACL-filtered K-hop subgraph around `from_id` using the Recursive CTE,
            // then run BFS over the authorized subgraph for deterministic shortest path.
            let sub = self
                .neighbors_k_hop(&[from_id.to_string()], max_hops, None, filter, 512)
                .await?;
            let temp = InMemoryGraphStore::new();
            temp.upsert_subgraph(sub).await?;
            temp.shortest_path(from_id, to_id, max_hops, filter).await
        }

        async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
            // #45 & S26: Collect every node referenced by `doc_id` before removing its source link,
            // then delete any node that now has ZERO remaining source links!
            let affected_ids: Vec<String> =
                sqlx::query_scalar("SELECT node_id FROM kg_node_sources WHERE doc_id = ?1")
                    .bind(doc_id)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| RagoError::Storage(e.to_string()))?;

            let _ = sqlx::query("DELETE FROM kg_node_sources WHERE doc_id = ?1")
                .bind(doc_id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?;

            let mut n = sqlx::query(
                "DELETE FROM kg_nodes
                 WHERE doc_id = ?1
                 AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = kg_nodes.node_id)",
            )
            .bind(doc_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?
            .rows_affected();

            for nid in affected_ids {
                n += sqlx::query(
                    "DELETE FROM kg_nodes
                     WHERE node_id = ?1
                     AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = kg_nodes.node_id)",
                )
                .bind(&nid)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
                .rows_affected();
            }

            let e = sqlx::query("DELETE FROM kg_edges WHERE doc_id = ?1")
                .bind(doc_id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
                .rows_affected();
            Ok(n + e)
        }

        async fn delete_by_subject(
            &self,
            tenant_id: &str,
            subject_id: &str,
        ) -> Result<u64, RagoError> {
            let affected_ids: Vec<String> = sqlx::query_scalar(
                "SELECT node_id FROM kg_node_sources WHERE tenant_id = ?1 AND subject_id = ?2",
            )
            .bind(tenant_id)
            .bind(subject_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?;

            let _ =
                sqlx::query("DELETE FROM kg_node_sources WHERE tenant_id = ?1 AND subject_id = ?2")
                    .bind(tenant_id)
                    .bind(subject_id)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| RagoError::Storage(e.to_string()))?;

            let mut n = sqlx::query(
                "DELETE FROM kg_nodes
                 WHERE tenant_id = ?1 AND subject_id = ?2
                 AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = kg_nodes.node_id)",
            )
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?
            .rows_affected();

            for nid in affected_ids {
                n += sqlx::query(
                    "DELETE FROM kg_nodes
                     WHERE node_id = ?1
                     AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = kg_nodes.node_id)",
                )
                .bind(&nid)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
                .rows_affected();
            }

            let e = sqlx::query("DELETE FROM kg_edges WHERE tenant_id = ?1 AND subject_id = ?2")
                .bind(tenant_id)
                .bind(subject_id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
                .rows_affected();
            Ok(n + e)
        }
    }

    /// S27: Projects `doc_id` and `metadata` of a shared SQLite node from the caller's
    /// authorized `kg_node_sources` row so metadata from unauthorized source documents never leaks.
    async fn project_sqlite_authorized_source(
        pool: &SqlitePool,
        node: &mut GraphNode,
        filter: &MetadataFilter,
    ) -> Result<bool, RagoError> {
        let rows = sqlx::query(
            "SELECT doc_id, metadata_json FROM kg_node_sources WHERE node_id = ?1 ORDER BY doc_id ASC",
        )
        .bind(&node.node_id)
        .fetch_all(pool)
        .await
        .map_err(|e| RagoError::Storage(format!("sqlite node source projection failed: {e}")))?;

        if rows.is_empty() {
            return Ok(matches_metadata_filter(&node.metadata, filter));
        }
        for row in rows {
            let doc_id: String = row
                .try_get("doc_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let meta_str: String = row.try_get("metadata_json").unwrap_or_default();
            let meta: BTreeMap<String, Value> = serde_json::from_str(&meta_str).unwrap_or_default();
            if matches_metadata_filter(&meta, filter) {
                node.doc_id = Some(doc_id);
                node.metadata = meta;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn val_opt_str(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    fn parse_sqlite_node(row: &sqlx::sqlite::SqliteRow) -> Result<GraphNode, RagoError> {
        let kind_str: String = row
            .try_get("kind")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let kind: GraphNodeKind =
            serde_json::from_str(&format!("\"{kind_str}\"")).unwrap_or(GraphNodeKind::Entity);
        let meta_str: String = row
            .try_get("metadata_json")
            .unwrap_or_else(|_| "{}".to_string());
        Ok(GraphNode {
            node_id: row
                .try_get("node_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            kind,
            label: row
                .try_get("label")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            canonical_key: row.try_get("canonical_key").ok().flatten(),
            doc_id: row.try_get("doc_id").ok().flatten(),
            summary: row.try_get("summary").ok().flatten(),
            metadata: serde_json::from_str(&meta_str).unwrap_or_default(),
        })
    }

    fn parse_sqlite_edge(row: &sqlx::sqlite::SqliteRow) -> Result<GraphEdge, RagoError> {
        let rel_str: String = row
            .try_get("relation")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let relation: GraphRelation =
            serde_json::from_str(&format!("\"{rel_str}\"")).unwrap_or(GraphRelation::RelatesTo);
        let meta_str: String = row
            .try_get("metadata_json")
            .unwrap_or_else(|_| "{}".to_string());
        let weight: f64 = row.try_get("weight").unwrap_or(1.0);
        Ok(GraphEdge {
            edge_id: row
                .try_get("edge_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            from_id: row
                .try_get("from_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            to_id: row
                .try_get("to_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            relation,
            weight: weight as f32,
            doc_id: row.try_get("doc_id").ok().flatten(),
            evidence_chunk_id: row.try_get("evidence_chunk_id").ok().flatten(),
            evidence_snippet: row.try_get("evidence_snippet").ok().flatten(),
            metadata: serde_json::from_str(&meta_str).unwrap_or_default(),
        })
    }
}

#[cfg(feature = "sqlite")]
pub use sqlite_graph::SqliteGraphStore;

// ============================================================================
// PostgreSQL Graph Store (JSONB + Recursive CTE)
// ============================================================================

#[cfg(feature = "pgvector")]
mod pg_graph {
    use super::*;
    use crate::pgvector::{PgBindValue, compile_pg_filter};
    use sqlx::{AssertSqlSafe, PgPool, Row};

    /// Enterprise PostgreSQL `KnowledgeGraphStore` using JSONB metadata + ACL-aware Recursive CTE.
    #[derive(Clone)]
    pub struct PostgresGraphStore {
        pool: PgPool,
    }

    impl PostgresGraphStore {
        pub async fn from_pool(pool: PgPool) -> Result<Self, RagoError> {
            let store = Self { pool };
            store.ensure_schema().await?;
            Ok(store)
        }

        pub async fn ensure_schema(&self) -> Result<(), RagoError> {
            let stmts = [
                "CREATE TABLE IF NOT EXISTS kg_nodes (
                    node_id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    label TEXT NOT NULL,
                    canonical_key TEXT,
                    doc_id TEXT,
                    summary TEXT,
                    metadata JSONB NOT NULL DEFAULT '{}'::jsonb
                )",
                "CREATE INDEX IF NOT EXISTS idx_pg_kg_nodes_canon ON kg_nodes(LOWER(canonical_key))",
                "CREATE TABLE IF NOT EXISTS kg_node_sources (
                    node_id TEXT NOT NULL,
                    doc_id TEXT NOT NULL,
                    metadata JSONB NOT NULL DEFAULT '{}'::jsonb,
                    PRIMARY KEY (node_id, doc_id)
                )",
                "CREATE INDEX IF NOT EXISTS idx_pg_kg_node_sources_doc ON kg_node_sources(doc_id)",
                "CREATE TABLE IF NOT EXISTS kg_edges (
                    edge_id TEXT PRIMARY KEY,
                    from_id TEXT NOT NULL,
                    to_id TEXT NOT NULL,
                    relation TEXT NOT NULL,
                    weight REAL NOT NULL DEFAULT 1.0,
                    doc_id TEXT,
                    evidence_chunk_id TEXT,
                    evidence_snippet TEXT,
                    metadata JSONB NOT NULL DEFAULT '{}'::jsonb
                )",
                "CREATE INDEX IF NOT EXISTS idx_pg_kg_edges_from ON kg_edges(from_id)",
                "CREATE INDEX IF NOT EXISTS idx_pg_kg_edges_to ON kg_edges(to_id)",
            ];
            for sql in stmts {
                sqlx::query(sql).execute(&self.pool).await.map_err(|e| {
                    RagoError::Storage(format!("postgres graph schema failed: {e}"))
                })?;
            }
            // #73: Backfill `kg_node_sources` from pre-existing `kg_nodes` rows on upgraded databases
            // so `EXISTS (SELECT 1 FROM kg_node_sources ...)` ACL queries remain backwards-compatible.
            sqlx::query(
                "INSERT INTO kg_node_sources (node_id, doc_id, metadata)
                 SELECT node_id, doc_id, metadata
                 FROM kg_nodes
                 WHERE doc_id IS NOT NULL AND doc_id <> ''
                 ON CONFLICT (node_id, doc_id) DO NOTHING",
            )
            .execute(&self.pool)
            .await
            .map_err(|e| {
                RagoError::Storage(format!("postgres kg_node_sources backfill failed: {e}"))
            })?;
            Ok(())
        }
    }

    #[async_trait]
    impl KnowledgeGraphStore for PostgresGraphStore {
        async fn upsert_subgraph(&self, subgraph: GraphSubgraph) -> Result<(), RagoError> {
            let mut id_remap: BTreeMap<String, String> = BTreeMap::new();
            for node in subgraph.nodes {
                let meta = serde_json::to_value(&node.metadata)?;
                if node.kind == GraphNodeKind::StubTarget {
                    if let Some(ref key) = node.canonical_key {
                        let existing: Option<String> = sqlx::query_scalar(
                            "SELECT node_id FROM kg_nodes WHERE kind <> 'stub_target' AND LOWER(canonical_key) = LOWER($1) LIMIT 1",
                        )
                        .bind(key)
                        .fetch_optional(&self.pool)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                        if let Some(real_id) = existing {
                            id_remap.insert(node.node_id, real_id);
                            continue;
                        }
                    }
                    sqlx::query(
                        "INSERT INTO kg_nodes (node_id, kind, label, canonical_key, doc_id, summary, metadata)
                         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (node_id) DO NOTHING",
                    )
                    .bind(&node.node_id)
                    .bind(node.kind.as_str())
                    .bind(&node.label)
                    .bind(&node.canonical_key)
                    .bind(&node.doc_id)
                    .bind(&node.summary)
                    .bind(meta)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                } else {
                    if let Some(ref key) = node.canonical_key {
                        let stub_rows = sqlx::query(
                            "SELECT node_id FROM kg_nodes WHERE kind = 'stub_target' AND LOWER(canonical_key) = LOWER($1)",
                        )
                        .bind(key)
                        .fetch_all(&self.pool)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                        for row in stub_rows {
                            if let Ok(stub_id) = row.try_get::<String, _>("node_id") {
                                id_remap.insert(stub_id.clone(), node.node_id.clone());
                                sqlx::query("UPDATE kg_edges SET to_id = $1 WHERE to_id = $2")
                                    .bind(&node.node_id)
                                    .bind(&stub_id)
                                    .execute(&self.pool)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                                sqlx::query("UPDATE kg_edges SET from_id = $1 WHERE from_id = $2")
                                    .bind(&node.node_id)
                                    .bind(&stub_id)
                                    .execute(&self.pool)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                                sqlx::query("DELETE FROM kg_nodes WHERE node_id = $1")
                                    .bind(&stub_id)
                                    .execute(&self.pool)
                                    .await
                                    .map_err(|e| RagoError::Storage(e.to_string()))?;
                            }
                        }
                    }
                    // #63 & S26: Persist per-document source metadata in `kg_node_sources` so shared
                    // entities preserve independent ACLs across documents and survive single-doc delete.
                    if let Some(ref src_doc_id) = node.doc_id {
                        sqlx::query(
                            "INSERT INTO kg_node_sources (node_id, doc_id, metadata)
                             VALUES ($1, $2, $3)
                             ON CONFLICT (node_id, doc_id) DO UPDATE SET
                                metadata = EXCLUDED.metadata",
                        )
                        .bind(&node.node_id)
                        .bind(src_doc_id)
                        .bind(&meta)
                        .execute(&self.pool)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                    }
                    if node.kind == GraphNodeKind::Entity {
                        sqlx::query(
                            "INSERT INTO kg_nodes (node_id, kind, label, canonical_key, doc_id, summary, metadata)
                             VALUES ($1, $2, $3, $4, $5, $6, $7)
                             ON CONFLICT (node_id) DO NOTHING",
                        )
                        .bind(&node.node_id)
                        .bind(node.kind.as_str())
                        .bind(&node.label)
                        .bind(&node.canonical_key)
                        .bind(&node.doc_id)
                        .bind(&node.summary)
                        .bind(meta)
                        .execute(&self.pool)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                    } else {
                        sqlx::query(
                            "INSERT INTO kg_nodes (node_id, kind, label, canonical_key, doc_id, summary, metadata)
                             VALUES ($1, $2, $3, $4, $5, $6, $7)
                             ON CONFLICT (node_id) DO UPDATE SET
                                kind = EXCLUDED.kind, label = EXCLUDED.label,
                                canonical_key = EXCLUDED.canonical_key, doc_id = EXCLUDED.doc_id,
                                summary = EXCLUDED.summary, metadata = EXCLUDED.metadata",
                        )
                        .bind(&node.node_id)
                        .bind(node.kind.as_str())
                        .bind(&node.label)
                        .bind(&node.canonical_key)
                        .bind(&node.doc_id)
                        .bind(&node.summary)
                        .bind(meta)
                        .execute(&self.pool)
                        .await
                        .map_err(|e| RagoError::Storage(e.to_string()))?;
                    }
                }
            }

            for mut edge in subgraph.edges {
                if let Some(m) = id_remap.get(&edge.from_id) {
                    edge.from_id = m.clone();
                }
                if let Some(m) = id_remap.get(&edge.to_id) {
                    edge.to_id = m.clone();
                }
                let meta = serde_json::to_value(&edge.metadata)?;
                sqlx::query(
                    "INSERT INTO kg_edges (edge_id, from_id, to_id, relation, weight, doc_id, evidence_chunk_id, evidence_snippet, metadata)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (edge_id) DO UPDATE SET
                        from_id = EXCLUDED.from_id, to_id = EXCLUDED.to_id, relation = EXCLUDED.relation,
                        weight = EXCLUDED.weight, doc_id = EXCLUDED.doc_id,
                        evidence_chunk_id = EXCLUDED.evidence_chunk_id,
                        evidence_snippet = EXCLUDED.evidence_snippet, metadata = EXCLUDED.metadata",
                )
                .bind(&edge.edge_id)
                .bind(&edge.from_id)
                .bind(&edge.to_id)
                .bind(edge.relation.as_str())
                .bind(edge.weight)
                .bind(&edge.doc_id)
                .bind(&edge.evidence_chunk_id)
                .bind(&edge.evidence_snippet)
                .bind(meta)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            }
            Ok(())
        }

        async fn neighbors_k_hop(
            &self,
            seed_ids: &[String],
            max_hops: usize,
            relations: Option<&[GraphRelation]>,
            filter: &MetadataFilter,
            limit: usize,
        ) -> Result<GraphSubgraph, RagoError> {
            if seed_ids.is_empty() || limit == 0 {
                return Ok(GraphSubgraph::default());
            }
            // $1 = seed_ids, $2 = max_hops, $3 = limit, $4.. = compiled filter
            // #63 & S26: Enforce authoritative multi-source ACL via `kg_node_sources` on every hop.
            let compiled = compile_pg_filter(filter, 4)?;
            let seed_acl = pg_multi_source_node_acl(&compiled.sql_clause, "n", "s1");
            let edge_acl = qualify_pg_metadata(&compiled.sql_clause, "e");
            let next_acl = pg_multi_source_node_acl(&compiled.sql_clause, "n2", "s2");

            let sql = format!(
                "WITH RECURSIVE walk(node_id, depth) AS (
                    SELECT n.node_id, 0
                    FROM kg_nodes n
                    WHERE n.node_id = ANY($1) AND ({seed_acl})
                    UNION
                    SELECT CASE WHEN e.from_id = w.node_id THEN e.to_id ELSE e.from_id END, w.depth + 1
                    FROM walk w
                    JOIN kg_edges e ON (e.from_id = w.node_id OR e.to_id = w.node_id)
                    JOIN kg_nodes n2 ON n2.node_id = (CASE WHEN e.from_id = w.node_id THEN e.to_id ELSE e.from_id END)
                    WHERE w.depth < $2 AND ({edge_acl}) AND ({next_acl})
                )
                SELECT DISTINCT n.node_id, n.kind, n.label, n.canonical_key, n.doc_id, n.summary, n.metadata
                FROM walk w JOIN kg_nodes n ON n.node_id = w.node_id
                LIMIT $3"
            );

            let mut q = sqlx::query(AssertSqlSafe(sql))
                .bind(seed_ids.to_vec())
                .bind(max_hops as i32)
                .bind(limit as i64);
            for b in compiled.bindings {
                q = match b {
                    PgBindValue::Text(s) => q.bind(s),
                    PgBindValue::TextArray(a) => q.bind(a),
                    PgBindValue::Int(i) => q.bind(i),
                };
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(format!("postgres recursive cte failed: {e}")))?;

            let mut nodes = Vec::new();
            let mut ids = Vec::new();
            for row in rows {
                let mut node = parse_pg_node(&row)?;
                if project_pg_authorized_source(&self.pool, &mut node, filter).await? {
                    ids.push(node.node_id.clone());
                    nodes.push(node);
                }
            }
            if ids.is_empty() {
                return Ok(GraphSubgraph::default());
            }

            let e_rows = sqlx::query(
                "SELECT edge_id, from_id, to_id, relation, weight, doc_id, evidence_chunk_id, evidence_snippet, metadata
                 FROM kg_edges WHERE from_id = ANY($1) AND to_id = ANY($1)",
            )
            .bind(&ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?;

            let mut edges = Vec::new();
            for row in e_rows {
                let edge = parse_pg_edge(&row)?;
                if let Some(allowed) = relations
                    && !allowed.contains(&edge.relation)
                {
                    continue;
                }
                if matches_metadata_filter(&edge.metadata, filter) {
                    edges.push(edge);
                }
            }
            Ok(GraphSubgraph { nodes, edges })
        }

        async fn find_nodes_by_query(
            &self,
            query: &str,
            kinds: Option<&[GraphNodeKind]>,
            filter: &MetadataFilter,
            limit: usize,
        ) -> Result<Vec<GraphNode>, RagoError> {
            let q_lower = query.trim().to_lowercase();
            if q_lower.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            let compiled = compile_pg_filter(filter, 1)?;
            let acl_sql = pg_multi_source_node_acl(&compiled.sql_clause, "n", "s");
            let sql = format!(
                "SELECT n.node_id, n.kind, n.label, n.canonical_key, n.doc_id, n.summary, n.metadata
                 FROM kg_nodes n
                 WHERE {acl_sql}"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for b in compiled.bindings {
                q = match b {
                    PgBindValue::Text(s) => q.bind(s),
                    PgBindValue::TextArray(a) => q.bind(a),
                    PgBindValue::Int(i) => q.bind(i),
                };
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let q_tokens: Vec<&str> = q_lower
                .split(|c: char| !c.is_alphanumeric() && c != '/' && c != '-')
                .filter(|t| t.chars().count() >= 2)
                .collect();
            let mut scored = Vec::new();
            for row in rows {
                let mut node = parse_pg_node(&row)?;
                if let Some(allowed) = kinds
                    && !allowed.contains(&node.kind)
                {
                    continue;
                }
                if !project_pg_authorized_source(&self.pool, &mut node, filter).await? {
                    continue;
                }
                let score = score_node_match(&node, &q_lower, &q_tokens);
                if score > 0.0 {
                    scored.push((score, node));
                }
            }
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            Ok(scored.into_iter().take(limit).map(|(_, n)| n).collect())
        }

        async fn get_node(
            &self,
            node_id: &str,
            filter: &MetadataFilter,
        ) -> Result<Option<GraphNode>, RagoError> {
            let compiled = compile_pg_filter(filter, 2)?;
            let acl_sql = pg_multi_source_node_acl(&compiled.sql_clause, "n", "s");
            let sql = format!(
                "SELECT n.node_id, n.kind, n.label, n.canonical_key, n.doc_id, n.summary, n.metadata
                 FROM kg_nodes n
                 WHERE n.node_id = $1 AND ({acl_sql})"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql)).bind(node_id);
            for b in compiled.bindings {
                q = match b {
                    PgBindValue::Text(s) => q.bind(s),
                    PgBindValue::TextArray(a) => q.bind(a),
                    PgBindValue::Int(i) => q.bind(i),
                };
            }
            let Some(row) = q
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
            else {
                return Ok(None);
            };
            let mut node = parse_pg_node(&row)?;
            if project_pg_authorized_source(&self.pool, &mut node, filter).await? {
                Ok(Some(node))
            } else {
                Ok(None)
            }
        }

        async fn shortest_path(
            &self,
            from_id: &str,
            to_id: &str,
            max_hops: usize,
            filter: &MetadataFilter,
        ) -> Result<Option<GraphPath>, RagoError> {
            let sub = self
                .neighbors_k_hop(&[from_id.to_string()], max_hops, None, filter, 512)
                .await?;
            let temp = InMemoryGraphStore::new();
            temp.upsert_subgraph(sub).await?;
            temp.shortest_path(from_id, to_id, max_hops, filter).await
        }

        async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
            // #63: Remove only this document's source link; delete shared entity nodes ONLY
            // when zero referencing source documents remain!
            let affected_ids: Vec<String> = sqlx::query_scalar(
                "DELETE FROM kg_node_sources WHERE doc_id = $1 RETURNING node_id",
            )
            .bind(doc_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?;

            let n = sqlx::query(
                "DELETE FROM kg_nodes n
                 WHERE (n.doc_id = $1 OR n.node_id = ANY($2))
                   AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = n.node_id)",
            )
            .bind(doc_id)
            .bind(&affected_ids)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?
            .rows_affected();
            let e = sqlx::query("DELETE FROM kg_edges WHERE doc_id = $1")
                .bind(doc_id)
                .execute(&self.pool)
                .await
                .map_err(|e| RagoError::Storage(e.to_string()))?
                .rows_affected();
            Ok(n + e)
        }

        async fn delete_by_subject(
            &self,
            tenant_id: &str,
            subject_id: &str,
        ) -> Result<u64, RagoError> {
            let affected_ids: Vec<String> = sqlx::query_scalar(
                "DELETE FROM kg_node_sources
                 WHERE metadata->>'tenant_id' = $1 AND metadata->>'subject_id' = $2
                 RETURNING node_id",
            )
            .bind(tenant_id)
            .bind(subject_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?;

            let n = sqlx::query(
                "DELETE FROM kg_nodes n
                 WHERE ((n.metadata->>'tenant_id' = $1 AND n.metadata->>'subject_id' = $2)
                        OR n.node_id = ANY($3))
                   AND NOT EXISTS (SELECT 1 FROM kg_node_sources s WHERE s.node_id = n.node_id)",
            )
            .bind(tenant_id)
            .bind(subject_id)
            .bind(&affected_ids)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?
            .rows_affected();
            let e = sqlx::query(
                "DELETE FROM kg_edges WHERE metadata->>'tenant_id' = $1 AND metadata->>'subject_id' = $2",
            )
            .bind(tenant_id)
            .bind(subject_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RagoError::Storage(e.to_string()))?
            .rows_affected();
            Ok(n + e)
        }
    }

    async fn project_pg_authorized_source(
        pool: &PgPool,
        node: &mut GraphNode,
        filter: &MetadataFilter,
    ) -> Result<bool, RagoError> {
        let rows = sqlx::query(
            "SELECT doc_id, metadata FROM kg_node_sources WHERE node_id = $1 ORDER BY doc_id ASC",
        )
        .bind(&node.node_id)
        .fetch_all(pool)
        .await
        .map_err(|e| RagoError::Storage(format!("postgres node source projection failed: {e}")))?;

        if rows.is_empty() {
            return Ok(matches_metadata_filter(&node.metadata, filter));
        }
        for row in rows {
            let doc_id: String = row
                .try_get("doc_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?;
            let meta_val: Value = row
                .try_get("metadata")
                .unwrap_or(Value::Object(Default::default()));
            let meta: BTreeMap<String, Value> =
                serde_json::from_value(meta_val).unwrap_or_default();
            if matches_metadata_filter(&meta, filter) {
                node.doc_id = Some(doc_id);
                node.metadata = meta;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn qualify_pg_metadata(clause: &str, alias: &str) -> String {
        // Single-pass replacement: `"metadata->"` is a prefix of both `"metadata->"` and
        // `"metadata->>"`, avoiding any double-prefixing!
        clause.replace("metadata->", &format!("{alias}.metadata->"))
    }

    pub(crate) fn pg_multi_source_node_acl(
        clause: &str,
        node_alias: &str,
        src_alias: &str,
    ) -> String {
        let node_acl = qualify_pg_metadata(clause, node_alias);
        let src_acl = qualify_pg_metadata(clause, src_alias);
        format!(
            "(CASE WHEN EXISTS (SELECT 1 FROM kg_node_sources {src_alias}_chk WHERE {src_alias}_chk.node_id = {node_alias}.node_id) \
              THEN EXISTS (SELECT 1 FROM kg_node_sources {src_alias} WHERE {src_alias}.node_id = {node_alias}.node_id AND ({src_acl})) \
              ELSE ({node_acl}) END)"
        )
    }

    fn parse_pg_node(row: &sqlx::postgres::PgRow) -> Result<GraphNode, RagoError> {
        let kind_str: String = row
            .try_get("kind")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let kind =
            serde_json::from_str(&format!("\"{kind_str}\"")).unwrap_or(GraphNodeKind::Entity);
        let meta_val: Value = row
            .try_get("metadata")
            .unwrap_or(Value::Object(Default::default()));
        Ok(GraphNode {
            node_id: row
                .try_get("node_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            kind,
            label: row
                .try_get("label")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            canonical_key: row.try_get("canonical_key").ok().flatten(),
            doc_id: row.try_get("doc_id").ok().flatten(),
            summary: row.try_get("summary").ok().flatten(),
            metadata: serde_json::from_value(meta_val).unwrap_or_default(),
        })
    }

    fn parse_pg_edge(row: &sqlx::postgres::PgRow) -> Result<GraphEdge, RagoError> {
        let rel_str: String = row
            .try_get("relation")
            .map_err(|e| RagoError::Storage(e.to_string()))?;
        let relation =
            serde_json::from_str(&format!("\"{rel_str}\"")).unwrap_or(GraphRelation::RelatesTo);
        let meta_val: Value = row
            .try_get("metadata")
            .unwrap_or(Value::Object(Default::default()));
        Ok(GraphEdge {
            edge_id: row
                .try_get("edge_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            from_id: row
                .try_get("from_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            to_id: row
                .try_get("to_id")
                .map_err(|e| RagoError::Storage(e.to_string()))?,
            relation,
            weight: row.try_get("weight").unwrap_or(1.0),
            doc_id: row.try_get("doc_id").ok().flatten(),
            evidence_chunk_id: row.try_get("evidence_chunk_id").ok().flatten(),
            evidence_snippet: row.try_get("evidence_snippet").ok().flatten(),
            metadata: serde_json::from_value(meta_val).unwrap_or_default(),
        })
    }
}

#[cfg(feature = "pgvector")]
pub use pg_graph::PostgresGraphStore;

#[cfg(all(test, feature = "pgvector"))]
mod pg_graph_tests {
    use super::pg_graph::{pg_multi_source_node_acl, qualify_pg_metadata};
    use crate::pgvector::compile_pg_filter;
    use rago_core::MetadataFilter;

    #[test]
    fn issue63_pg_multi_source_acl_qualifies_both_scalar_and_array_without_double_prefix() {
        let filter = MetadataFilter::And(vec![
            MetadataFilter::Equals {
                field: "tenant_id".to_string(),
                value: "t1".to_string(),
            },
            MetadataFilter::In {
                field: "departments".to_string(),
                values: vec!["legal".to_string()],
            },
        ]);
        let compiled = compile_pg_filter(&filter, 1).unwrap();
        let qualified = qualify_pg_metadata(&compiled.sql_clause, "s");
        assert!(qualified.contains("s.metadata->>'tenant_id'"));
        assert!(qualified.contains("s.metadata->'departments' ?|"));
        assert!(!qualified.contains("s.s.metadata"));

        let acl = pg_multi_source_node_acl(&compiled.sql_clause, "n", "s");
        assert!(acl.contains("CASE WHEN EXISTS (SELECT 1 FROM kg_node_sources s_chk"));
        assert!(acl.contains("s.metadata->>'tenant_id'"));
        assert!(acl.contains("n.metadata->>'tenant_id'"));
    }
}
