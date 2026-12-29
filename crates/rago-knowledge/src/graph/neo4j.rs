use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use rago_core::{MetadataFilter, RagoError};
use serde_json::{Value, json};

use crate::graph::schema::{
    GraphEdge, GraphNode, GraphNodeKind, GraphPath, GraphRelation, GraphSubgraph,
};
use crate::graph::store::KnowledgeGraphStore;
use crate::store::matches_metadata_filter;

fn validate_field_name(field: &str) -> Result<(), RagoError> {
    if field.is_empty()
        || !field
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(RagoError::InvalidSpec(format!(
            "invalid metadata filter field name '{field}'"
        )));
    }
    Ok(())
}

/// Compiles a `rago_core::MetadataFilter` into a strictly parameterized Cypher predicate
/// against flattened `meta_<field>` properties on node/relationship `alias`.
/// Executed INSIDE Neo4j on EVERY seed node, intermediate node, and traversed edge (ACL-aware K-hop!).
pub fn compile_neo4j_filter(
    filter: &MetadataFilter,
    alias: &str,
    params: &mut BTreeMap<String, Value>,
    next_idx: &mut usize,
) -> Result<String, RagoError> {
    validate_field_name(alias)?;
    compile_cypher_node(filter, alias, params, next_idx)
}

fn compile_cypher_node(
    filter: &MetadataFilter,
    alias: &str,
    params: &mut BTreeMap<String, Value>,
    next_idx: &mut usize,
) -> Result<String, RagoError> {
    match filter {
        MetadataFilter::None => Ok("true".to_string()),
        MetadataFilter::Equals { field, value } => {
            validate_field_name(field)?;
            let pname = format!("acl_{}", *next_idx);
            *next_idx += 1;
            params.insert(pname.clone(), Value::String(value.clone()));
            Ok(format!("(toString({alias}.`meta_{field}`) = ${pname})"))
        }
        MetadataFilter::In { field, values } => {
            validate_field_name(field)?;
            if values.is_empty() {
                return Ok("false".to_string());
            }
            let pname = format!("acl_{}", *next_idx);
            *next_idx += 1;
            params.insert(
                pname.clone(),
                Value::Array(values.iter().cloned().map(Value::String).collect()),
            );
            Ok(format!(
                "(toString({alias}.`meta_{field}`) IN ${pname} OR ANY(x IN coalesce({alias}.`meta_{field}`, []) WHERE toString(x) IN ${pname}))"
            ))
        }
        MetadataFilter::LteInt { field, value } => {
            validate_field_name(field)?;
            let pname = format!("acl_{}", *next_idx);
            *next_idx += 1;
            params.insert(pname.clone(), json!(value));
            Ok(format!(
                "({alias}.`meta_{field}` IS NOT NULL AND toInteger({alias}.`meta_{field}`) <= ${pname})"
            ))
        }
        MetadataFilter::And(children) => {
            if children.is_empty() {
                return Ok("true".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_cypher_node(child, alias, params, next_idx)?);
            }
            Ok(format!("({})", parts.join(" AND ")))
        }
        MetadataFilter::Or(children) => {
            if children.is_empty() {
                return Ok("false".to_string());
            }
            let mut parts = Vec::with_capacity(children.len());
            for child in children {
                parts.push(compile_cypher_node(child, alias, params, next_idx)?);
            }
            Ok(format!("({})", parts.join(" OR ")))
        }
    }
}

#[derive(Debug, Clone)]
enum Neo4jAuth {
    None,
    Basic(String),
    Bearer(String),
}

/// Enterprise **Neo4j 5.x+** `KnowledgeGraphStore` powered by the official
/// **Neo4j HTTP Query API v2** (`/db/{database}/query/v2`) with zero extra native dependencies.
///
/// Preserves all Rago Graph KB invariants:
/// - **ACL-Aware Per-Hop Traversal:** Every seed node, intermediate node, and relationship in
///   `neighbors_k_hop` and `shortest_path` is filtered inside Cypher via `ALL(...)` predicates.
/// - **Auto-Resolve `StubTarget`:** Automatically rewires stub references to real nodes by
///   `canonical_key` regardless of document ingestion order.
/// - **Right-to-Erasure:** `DETACH DELETE` removes all subject-owned nodes & relationships.
#[derive(Debug, Clone)]
pub struct Neo4jGraphStore {
    base_url: String,
    database: String,
    auth: Neo4jAuth,
    client: reqwest::Client,
}

impl Neo4jGraphStore {
    pub fn new(
        base_url: impl Into<String>,
        database: impl Into<String>,
    ) -> Result<Self, RagoError> {
        let db = database.into();
        validate_field_name(&db)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| RagoError::Internal(format!("failed building Neo4j client: {e}")))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            database: db,
            auth: Neo4jAuth::None,
            client,
        })
    }

    pub fn with_basic_auth(mut self, username: &str, password: &str) -> Self {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        self.auth = Neo4jAuth::Basic(encoded);
        self
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.auth = Neo4jAuth::Bearer(token.into());
        self
    }

    /// Creates uniqueness & lookup indexes for `:RagoNode` in Neo4j 5.x.
    pub async fn ensure_indexes(&self) -> Result<(), RagoError> {
        let stmts = [
            "CREATE CONSTRAINT rago_node_id IF NOT EXISTS FOR (n:RagoNode) REQUIRE n.node_id IS UNIQUE",
            "CREATE INDEX rago_node_canon IF NOT EXISTS FOR (n:RagoNode) ON (n.canonical_key_lower)",
            "CREATE INDEX rago_node_doc IF NOT EXISTS FOR (n:RagoNode) ON (n.doc_id)",
        ];
        for stmt in stmts {
            let _ = self.query_cypher(stmt, BTreeMap::new()).await?;
        }
        Ok(())
    }

    async fn query_cypher(
        &self,
        statement: &str,
        parameters: BTreeMap<String, Value>,
    ) -> Result<Neo4jQueryResult, RagoError> {
        let url = format!("{}/db/{}/query/v2", self.base_url, self.database);
        let mut req = self.client.post(&url).json(&json!({
            "statement": statement,
            "parameters": parameters
        }));
        req = match &self.auth {
            Neo4jAuth::None => req,
            Neo4jAuth::Basic(b64) => req.header("Authorization", format!("Basic {b64}")),
            Neo4jAuth::Bearer(tok) => req.bearer_auth(tok),
        };
        let resp = req
            .send()
            .await
            .map_err(|_| RagoError::Storage("neo4j endpoint unreachable".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Storage(format!(
                "neo4j returned HTTP status {}",
                resp.status().as_u16()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|_| RagoError::Storage("neo4j returned malformed JSON".to_string()))?;
        if let Some(errs) = body.get("errors").and_then(Value::as_array)
            && !errs.is_empty()
        {
            let code = errs[0]
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("Neo.Error");
            return Err(RagoError::Storage(format!(
                "neo4j cypher execution error ({code})"
            )));
        }
        let fields = body
            .pointer("/data/fields")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let values = body
            .pointer("/data/values")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(|r| r.as_array().cloned()).collect())
            .unwrap_or_default();
        Ok(Neo4jQueryResult { fields, values })
    }
}

struct Neo4jQueryResult {
    fields: Vec<String>,
    values: Vec<Vec<Value>>,
}

impl Neo4jQueryResult {
    fn col_index(&self, name: &str) -> Option<usize> {
        self.fields.iter().position(|f| f == name)
    }
}

fn flatten_metadata_props(metadata: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let mut props = BTreeMap::new();
    for (k, v) in metadata {
        if validate_field_name(k).is_ok() {
            match v {
                Value::String(_) | Value::Number(_) | Value::Bool(_) => {
                    props.insert(format!("meta_{k}"), v.clone());
                }
                Value::Array(arr) => {
                    let prims: Vec<Value> = arr
                        .iter()
                        .filter(|x| x.is_string() || x.is_number() || x.is_boolean())
                        .cloned()
                        .collect();
                    props.insert(format!("meta_{k}"), Value::Array(prims));
                }
                _ => {}
            }
        }
    }
    props
}

fn build_node_props(node: &GraphNode) -> Result<Value, RagoError> {
    let mut props = flatten_metadata_props(&node.metadata);
    props.insert("node_id".to_string(), json!(node.node_id));
    props.insert("kind".to_string(), json!(node.kind.as_str()));
    props.insert("label".to_string(), json!(node.label));
    if let Some(ref ck) = node.canonical_key {
        props.insert("canonical_key".to_string(), json!(ck));
        props.insert("canonical_key_lower".to_string(), json!(ck.to_lowercase()));
    }
    if let Some(ref d) = node.doc_id {
        props.insert("doc_id".to_string(), json!(d));
    }
    if let Some(ref s) = node.summary {
        props.insert("summary".to_string(), json!(s));
    }
    props.insert(
        "metadata_json".to_string(),
        Value::String(serde_json::to_string(&node.metadata)?),
    );
    Ok(Value::Object(props.into_iter().collect()))
}

fn build_edge_props(edge: &GraphEdge) -> Result<Value, RagoError> {
    let mut props = flatten_metadata_props(&edge.metadata);
    props.insert("edge_id".to_string(), json!(edge.edge_id));
    props.insert("from_id".to_string(), json!(edge.from_id));
    props.insert("to_id".to_string(), json!(edge.to_id));
    props.insert("relation".to_string(), json!(edge.relation.as_str()));
    props.insert("weight".to_string(), json!(edge.weight));
    if let Some(ref d) = edge.doc_id {
        props.insert("doc_id".to_string(), json!(d));
    }
    if let Some(ref cid) = edge.evidence_chunk_id {
        props.insert("evidence_chunk_id".to_string(), json!(cid));
    }
    if let Some(ref snip) = edge.evidence_snippet {
        props.insert("evidence_snippet".to_string(), json!(snip));
    }
    props.insert(
        "metadata_json".to_string(),
        Value::String(serde_json::to_string(&edge.metadata)?),
    );
    Ok(Value::Object(props.into_iter().collect()))
}

#[async_trait]
impl KnowledgeGraphStore for Neo4jGraphStore {
    async fn upsert_subgraph(&self, subgraph: GraphSubgraph) -> Result<(), RagoError> {
        let mut id_remap: BTreeMap<String, String> = BTreeMap::new();

        for node in subgraph.nodes {
            let props = build_node_props(&node)?;
            let canon_low = node.canonical_key.as_deref().map(str::to_lowercase);

            if node.kind == GraphNodeKind::StubTarget {
                if let Some(ref key) = canon_low {
                    let res = self
                        .query_cypher(
                            "MATCH (real:RagoNode) WHERE real.kind <> 'stub_target' AND real.canonical_key_lower = $key RETURN real.node_id AS real_id LIMIT 1",
                            BTreeMap::from([("key".to_string(), json!(key))]),
                        )
                        .await?;
                    if let Some(real_id) = res
                        .values
                        .first()
                        .and_then(|r| r.first())
                        .and_then(Value::as_str)
                    {
                        id_remap.insert(node.node_id, real_id.to_string());
                        continue;
                    }
                }
                self.query_cypher(
                    "MERGE (n:RagoNode {node_id: $node_id}) ON CREATE SET n += $props",
                    BTreeMap::from([
                        ("node_id".to_string(), json!(node.node_id)),
                        ("props".to_string(), props),
                    ]),
                )
                .await?;
            } else {
                // Real node: upsert then auto-resolve any StubTarget sharing canonical_key_lower!
                self.query_cypher(
                    "MERGE (n:RagoNode {node_id: $node_id}) SET n += $props",
                    BTreeMap::from([
                        ("node_id".to_string(), json!(node.node_id)),
                        ("props".to_string(), props),
                    ]),
                )
                .await?;

                if let Some(ref key) = canon_low {
                    // Migrate incoming edges from stub -> real node, then delete stub.
                    let _ = self
                        .query_cypher(
                            "MATCH (stub:RagoNode {kind: 'stub_target', canonical_key_lower: $key}), (real:RagoNode {node_id: $real_id})
                             OPTIONAL MATCH (src:RagoNode)-[r:RAGO_REL]->(stub)
                             FOREACH (_ IN CASE WHEN r IS NOT NULL THEN [1] ELSE [] END |
                                MERGE (src)-[nr:RAGO_REL {edge_id: r.edge_id}]->(real)
                                SET nr = properties(r), nr.to_id = $real_id
                             )
                             WITH stub, real
                             OPTIONAL MATCH (stub)-[r2:RAGO_REL]->(dst:RagoNode)
                             FOREACH (_ IN CASE WHEN r2 IS NOT NULL THEN [1] ELSE [] END |
                                MERGE (real)-[nr2:RAGO_REL {edge_id: r2.edge_id}]->(dst)
                                SET nr2 = properties(r2), nr2.from_id = $real_id
                             )
                             DETACH DELETE stub",
                            BTreeMap::from([
                                ("key".to_string(), json!(key)),
                                ("real_id".to_string(), json!(node.node_id)),
                            ]),
                        )
                        .await?;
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
            let props = build_edge_props(&edge)?;
            self.query_cypher(
                "MATCH (a:RagoNode {node_id: $from_id}), (b:RagoNode {node_id: $to_id})
                 MERGE (a)-[r:RAGO_REL {edge_id: $edge_id}]->(b)
                 SET r += $props",
                BTreeMap::from([
                    ("from_id".to_string(), json!(edge.from_id)),
                    ("to_id".to_string(), json!(edge.to_id)),
                    ("edge_id".to_string(), json!(edge.edge_id)),
                    ("props".to_string(), props),
                ]),
            )
            .await?;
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
        let hops = max_hops.clamp(1, 6);
        let mut params = BTreeMap::new();
        params.insert("seeds".to_string(), json!(seed_ids));
        params.insert("limit".to_string(), json!(limit as i64));

        let mut next_idx = 1usize;
        let seed_acl = compile_neo4j_filter(filter, "seed", &mut params, &mut next_idx)?;
        let node_acl = compile_neo4j_filter(filter, "n", &mut params, &mut next_idx)?;
        let edge_acl = compile_neo4j_filter(filter, "r", &mut params, &mut next_idx)?;

        let rel_guard = if let Some(rels) = relations {
            if rels.is_empty() {
                return Ok(GraphSubgraph::default());
            }
            let rel_strs: Vec<&str> = rels.iter().map(GraphRelation::as_str).collect();
            params.insert("relations".to_string(), json!(rel_strs));
            " AND r.relation IN $relations".to_string()
        } else {
            String::new()
        };

        // ACL enforced on seed, EVERY node along the path, AND EVERY edge along the path!
        let cypher = format!(
            "MATCH (seed:RagoNode)
             WHERE seed.node_id IN $seeds AND ({seed_acl})
             OPTIONAL MATCH p = (seed)-[:RAGO_REL*1..{hops}]-(target:RagoNode)
             WHERE ALL(n IN nodes(p) WHERE ({node_acl}))
               AND ALL(r IN relationships(p) WHERE ({edge_acl}){rel_guard})
             WITH collect(DISTINCT seed) + reduce(acc = [], x IN collect(nodes(p)) | acc + x) AS all_nodes,
                  reduce(acc = [], y IN collect(relationships(p)) | acc + y) AS all_rels
             RETURN [x IN all_nodes WHERE x IS NOT NULL | properties(x)][0..$limit] AS nodes,
                    [r IN all_rels WHERE r IS NOT NULL | properties(r)] AS edges"
        );

        let res = self.query_cypher(&cypher, params).await?;
        parse_subgraph_row(&res, filter)
    }

    async fn find_nodes_by_query(
        &self,
        query: &str,
        kinds: Option<&[GraphNodeKind]>,
        filter: &MetadataFilter,
        limit: usize,
    ) -> Result<Vec<GraphNode>, RagoError> {
        let q_low = query.trim().to_lowercase();
        if q_low.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let mut params = BTreeMap::new();
        params.insert("q".to_string(), json!(q_low));
        params.insert("limit".to_string(), json!(limit as i64));

        let mut next_idx = 1usize;
        let acl = compile_neo4j_filter(filter, "n", &mut params, &mut next_idx)?;
        let kind_guard = if let Some(ks) = kinds {
            let strs: Vec<&str> = ks.iter().map(GraphNodeKind::as_str).collect();
            params.insert("kinds".to_string(), json!(strs));
            " AND n.kind IN $kinds".to_string()
        } else {
            String::new()
        };

        let cypher = format!(
            "MATCH (n:RagoNode)
             WHERE ({acl}){kind_guard}
               AND (toLower(coalesce(n.label, '')) CONTAINS $q
                    OR coalesce(n.canonical_key_lower, '') CONTAINS $q
                    OR toLower(coalesce(n.summary, '')) CONTAINS $q)
             RETURN properties(n) AS node
             LIMIT $limit"
        );

        let res = self.query_cypher(&cypher, params).await?;
        let mut nodes = Vec::new();
        for row in &res.values {
            if let Some(val) = row.first()
                && let Some(node) = parse_node_props(val)
                && matches_metadata_filter(&node.metadata, filter)
            {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }

    async fn get_node(
        &self,
        node_id: &str,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphNode>, RagoError> {
        let mut params = BTreeMap::new();
        params.insert("node_id".to_string(), json!(node_id));
        let mut next_idx = 1usize;
        let acl = compile_neo4j_filter(filter, "n", &mut params, &mut next_idx)?;
        let cypher = format!(
            "MATCH (n:RagoNode {{node_id: $node_id}}) WHERE ({acl}) RETURN properties(n) AS node LIMIT 1"
        );
        let res = self.query_cypher(&cypher, params).await?;
        Ok(res
            .values
            .first()
            .and_then(|r| r.first())
            .and_then(parse_node_props)
            .filter(|n| matches_metadata_filter(&n.metadata, filter)))
    }

    async fn shortest_path(
        &self,
        from_id: &str,
        to_id: &str,
        max_hops: usize,
        filter: &MetadataFilter,
    ) -> Result<Option<GraphPath>, RagoError> {
        let hops = max_hops.clamp(1, 6);
        let mut params = BTreeMap::new();
        params.insert("from_id".to_string(), json!(from_id));
        params.insert("to_id".to_string(), json!(to_id));

        let mut next_idx = 1usize;
        let node_acl = compile_neo4j_filter(filter, "n", &mut params, &mut next_idx)?;
        let edge_acl = compile_neo4j_filter(filter, "r", &mut params, &mut next_idx)?;

        let cypher = format!(
            "MATCH (a:RagoNode {{node_id: $from_id}}), (b:RagoNode {{node_id: $to_id}})
             MATCH p = shortestPath((a)-[:RAGO_REL*..{hops}]-(b))
             WHERE ALL(n IN nodes(p) WHERE ({node_acl}))
               AND ALL(r IN relationships(p) WHERE ({edge_acl}))
             RETURN [x IN nodes(p) | properties(x)] AS nodes,
                    [r IN relationships(p) | properties(r)] AS edges
             LIMIT 1"
        );

        let res = self.query_cypher(&cypher, params).await?;
        let sub = parse_subgraph_row(&res, filter)?;
        if sub.nodes.is_empty() {
            Ok(None)
        } else {
            Ok(Some(GraphPath {
                nodes: sub.nodes,
                edges: sub.edges,
            }))
        }
    }

    async fn delete_by_doc(&self, doc_id: &str) -> Result<u64, RagoError> {
        let res = self
            .query_cypher(
                "MATCH (n:RagoNode {doc_id: $doc_id}) WITH collect(n) AS ns FOREACH (x IN ns | DETACH DELETE x) RETURN size(ns) AS deleted",
                BTreeMap::from([("doc_id".to_string(), json!(doc_id))]),
            )
            .await?;
        Ok(res
            .values
            .first()
            .and_then(|r| r.first())
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    async fn delete_by_subject(&self, tenant_id: &str, subject_id: &str) -> Result<u64, RagoError> {
        let res = self
            .query_cypher(
                "MATCH (n:RagoNode)
                 WHERE toString(n.`meta_tenant_id`) = $tenant_id AND toString(n.`meta_subject_id`) = $subject_id
                 WITH collect(n) AS ns
                 FOREACH (x IN ns | DETACH DELETE x)
                 RETURN size(ns) AS deleted",
                BTreeMap::from([
                    ("tenant_id".to_string(), json!(tenant_id)),
                    ("subject_id".to_string(), json!(subject_id)),
                ]),
            )
            .await?;
        Ok(res
            .values
            .first()
            .and_then(|r| r.first())
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }
}

fn parse_subgraph_row(
    res: &Neo4jQueryResult,
    filter: &MetadataFilter,
) -> Result<GraphSubgraph, RagoError> {
    let Some(row) = res.values.first() else {
        return Ok(GraphSubgraph::default());
    };
    let n_idx = res.col_index("nodes").unwrap_or(0);
    let e_idx = res.col_index("edges").unwrap_or(1);

    let mut nodes = Vec::new();
    let mut seen_nodes = BTreeSet::new();
    if let Some(arr) = row.get(n_idx).and_then(Value::as_array) {
        for v in arr {
            if let Some(node) = parse_node_props(v)
                && matches_metadata_filter(&node.metadata, filter)
                && seen_nodes.insert(node.node_id.clone())
            {
                nodes.push(node);
            }
        }
    }

    let mut edges = Vec::new();
    let mut seen_edges = BTreeSet::new();
    if let Some(arr) = row.get(e_idx).and_then(Value::as_array) {
        for v in arr {
            if let Some(edge) = parse_edge_props(v)
                && matches_metadata_filter(&edge.metadata, filter)
                && seen_edges.insert(edge.edge_id.clone())
            {
                edges.push(edge);
            }
        }
    }

    Ok(GraphSubgraph { nodes, edges })
}

fn parse_node_props(v: &Value) -> Option<GraphNode> {
    let node_id = v.get("node_id")?.as_str()?.to_string();
    let kind_str = v.get("kind").and_then(Value::as_str).unwrap_or("entity");
    let kind: GraphNodeKind =
        serde_json::from_str(&format!("\"{kind_str}\"")).unwrap_or(GraphNodeKind::Entity);
    let label = v
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or(&node_id)
        .to_string();
    let metadata: BTreeMap<String, Value> = v
        .get("metadata_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Some(GraphNode {
        node_id,
        kind,
        label,
        canonical_key: v
            .get("canonical_key")
            .and_then(Value::as_str)
            .map(String::from),
        doc_id: v.get("doc_id").and_then(Value::as_str).map(String::from),
        summary: v.get("summary").and_then(Value::as_str).map(String::from),
        metadata,
    })
}

fn parse_edge_props(v: &Value) -> Option<GraphEdge> {
    let edge_id = v.get("edge_id")?.as_str()?.to_string();
    let from_id = v.get("from_id")?.as_str()?.to_string();
    let to_id = v.get("to_id")?.as_str()?.to_string();
    let rel_str = v
        .get("relation")
        .and_then(Value::as_str)
        .unwrap_or("RELATES_TO");
    let relation: GraphRelation =
        serde_json::from_str(&format!("\"{rel_str}\"")).unwrap_or(GraphRelation::RelatesTo);
    let metadata: BTreeMap<String, Value> = v
        .get("metadata_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Some(GraphEdge {
        edge_id,
        from_id,
        to_id,
        relation,
        weight: v.get("weight").and_then(Value::as_f64).unwrap_or(1.0) as f32,
        doc_id: v.get("doc_id").and_then(Value::as_str).map(String::from),
        evidence_chunk_id: v
            .get("evidence_chunk_id")
            .and_then(Value::as_str)
            .map(String::from),
        evidence_snippet: v
            .get("evidence_snippet")
            .and_then(Value::as_str)
            .map(String::from),
        metadata,
    })
}
