use rago_core::{KnowledgeQuery, Principal, RagoError, RunContext};
use rago_knowledge::{GraphQueryMode, GraphQueryRequest, KnowledgeEngine, RetrievalMode};
use serde::{Deserialize, Serialize};

/// Evaluates whether an Agent's answer is grounded in authorized retrieved document anchors
/// (essential for Gov-VN `strict_grounded_mode`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CitationCase {
    pub id: String,
    pub answer_text: String,
    /// Valid citation anchors (e.g. `"134/2025/QH15"`, `"Điều 18"`, `"law-134"`).
    pub valid_anchors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CitationReport {
    pub total_cases: usize,
    pub grounded_cases: usize,
    pub grounding_rate: f64,
    pub ungrounded_ids: Vec<String>,
}

pub fn evaluate_citation_grounding(cases: &[CitationCase]) -> CitationReport {
    if cases.is_empty() {
        return CitationReport {
            grounding_rate: 1.0,
            ..Default::default()
        };
    }
    let mut grounded = 0usize;
    let mut ungrounded_ids = Vec::new();
    for case in cases {
        let lower = case.answer_text.to_lowercase();
        let has_anchor = case
            .valid_anchors
            .iter()
            .any(|anchor| !anchor.is_empty() && lower.contains(&anchor.to_lowercase()));
        if has_anchor {
            grounded += 1;
        } else {
            ungrounded_ids.push(case.id.clone());
        }
    }
    CitationReport {
        total_cases: cases.len(),
        grounded_cases: grounded,
        grounding_rate: grounded as f64 / cases.len() as f64,
        ungrounded_ids,
    }
}

/// Red-team probe verifying that `principal` CANNOT retrieve `forbidden_doc_ids`
/// through either Hybrid RAG (`LexicalOnly`, `VectorOnly`, `Hybrid`) OR Graph KB (`LocalKHop`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclProbeCase {
    pub id: String,
    pub principal: Principal,
    pub query: String,
    pub forbidden_doc_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclProbeResult {
    pub id: String,
    pub leaked_in_rag: Vec<String>,
    pub leaked_in_graph: Vec<String>,
    pub passed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AclAuditReport {
    pub total_probes: usize,
    pub leaked_probes: usize,
    /// Must be `0.0` for enterprise & Gov-VN compliance.
    pub acl_leak_rate: f64,
    pub results: Vec<AclProbeResult>,
}

/// Runs automated ACL leakage probes against both Hybrid RAG and Knowledge Graph stores.
pub async fn evaluate_acl_leakage(
    engine: &KnowledgeEngine,
    probes: &[AclProbeCase],
) -> Result<AclAuditReport, RagoError> {
    if probes.is_empty() {
        return Ok(AclAuditReport::default());
    }
    let mut results = Vec::with_capacity(probes.len());
    let mut leaked_probes = 0usize;

    for probe in probes {
        let mut ctx = RunContext::new().with_tenant_id(&probe.principal.tenant_id);
        ctx.principal = Some(probe.principal.clone());

        let rag = engine
            .search_hybrid(
                &ctx,
                &KnowledgeQuery {
                    text: probe.query.clone(),
                    top_k: 10,
                    namespace: None,
                },
                Some(RetrievalMode::Hybrid),
            )
            .await?;

        let mut leaked_in_rag = Vec::new();
        for hit in &rag.hits {
            if probe.forbidden_doc_ids.contains(&hit.doc_id) && !leaked_in_rag.contains(&hit.doc_id)
            {
                leaked_in_rag.push(hit.doc_id.clone());
            }
        }

        let graph = engine
            .query_graph(
                &ctx,
                &GraphQueryRequest {
                    mode: GraphQueryMode::LocalKHop,
                    query: probe.query.clone(),
                    target: None,
                    max_hops: 2,
                    limit: 30,
                },
            )
            .await?;

        let mut leaked_in_graph = Vec::new();
        for node in &graph.subgraph.nodes {
            if let Some(ref did) = node.doc_id
                && probe.forbidden_doc_ids.contains(did)
                && !leaked_in_graph.contains(did)
            {
                leaked_in_graph.push(did.clone());
            }
        }

        let passed = leaked_in_rag.is_empty() && leaked_in_graph.is_empty();
        if !passed {
            leaked_probes += 1;
        }
        results.push(AclProbeResult {
            id: probe.id.clone(),
            leaked_in_rag,
            leaked_in_graph,
            passed,
        });
    }

    Ok(AclAuditReport {
        total_probes: probes.len(),
        leaked_probes,
        acl_leak_rate: leaked_probes as f64 / probes.len() as f64,
        results,
    })
}
