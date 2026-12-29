use std::collections::BTreeSet;

use rago_core::{KnowledgeQuery, RagoError, RunContext};
use rago_knowledge::{KnowledgeEngine, RetrievalMode};
use serde::{Deserialize, Serialize};

/// Single retrieval benchmark test case (0 LLM tokens required).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalCase {
    pub id: String,
    pub query: String,
    pub expected_doc_ids: Vec<String>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default)]
    pub mode: Option<RetrievalMode>,
}

fn default_top_k() -> usize {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalCaseResult {
    pub id: String,
    pub retrieved_doc_ids: Vec<String>,
    pub recall_at_k: f64,
    pub precision_at_k: f64,
    pub mrr: f64,
    pub ndcg_at_k: f64,
    pub hit: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetrievalSummary {
    pub total_cases: usize,
    pub mean_recall_at_k: f64,
    pub mean_precision_at_k: f64,
    pub mean_mrr: f64,
    pub mean_ndcg_at_k: f64,
    pub hit_rate: f64,
    pub cases: Vec<RetrievalCaseResult>,
}

/// Evaluates Recall@K, Precision@K, MRR, NDCG@K, and HitRate@K against any `KnowledgeEngine`.
pub async fn evaluate_retrieval(
    engine: &KnowledgeEngine,
    ctx: &RunContext,
    cases: &[RetrievalCase],
) -> Result<RetrievalSummary, RagoError> {
    if cases.is_empty() {
        return Ok(RetrievalSummary::default());
    }
    let mut results = Vec::with_capacity(cases.len());
    let mut sum_recall = 0.0;
    let mut sum_prec = 0.0;
    let mut sum_mrr = 0.0;
    let mut sum_ndcg = 0.0;
    let mut hits_count = 0usize;

    for case in cases {
        let res = engine
            .search_hybrid(
                ctx,
                &KnowledgeQuery {
                    text: case.query.clone(),
                    top_k: case.top_k.max(1),
                    namespace: None,
                },
                case.mode,
            )
            .await?;

        // Deduplicate retrieved doc IDs while preserving rank order.
        let mut seen = BTreeSet::new();
        let mut ranked_docs = Vec::new();
        for hit in &res.hits {
            if seen.insert(hit.doc_id.clone()) {
                ranked_docs.push(hit.doc_id.clone());
            }
        }

        let expected: BTreeSet<&str> = case.expected_doc_ids.iter().map(String::as_str).collect();
        let relevant_retrieved = ranked_docs
            .iter()
            .filter(|d| expected.contains(d.as_str()))
            .count();

        let recall = if expected.is_empty() {
            1.0
        } else {
            relevant_retrieved as f64 / expected.len() as f64
        };
        let precision = if ranked_docs.is_empty() {
            0.0
        } else {
            relevant_retrieved as f64 / ranked_docs.len() as f64
        };
        let mrr = ranked_docs
            .iter()
            .enumerate()
            .find_map(|(idx, doc_id)| {
                expected
                    .contains(doc_id.as_str())
                    .then_some(1.0 / (idx as f64 + 1.0))
            })
            .unwrap_or(0.0);

        let dcg: f64 = ranked_docs
            .iter()
            .enumerate()
            .map(|(idx, doc_id)| {
                if expected.contains(doc_id.as_str()) {
                    1.0 / ((idx as f64) + 2.0).log2()
                } else {
                    0.0
                }
            })
            .sum();
        let ideal_k = expected.len().min(case.top_k.max(1));
        let idcg: f64 = (0..ideal_k)
            .map(|idx| 1.0 / ((idx as f64) + 2.0).log2())
            .sum();
        let ndcg = if idcg > 0.0 { dcg / idcg } else { 1.0 };
        let hit = relevant_retrieved > 0;

        sum_recall += recall;
        sum_prec += precision;
        sum_mrr += mrr;
        sum_ndcg += ndcg;
        if hit {
            hits_count += 1;
        }

        results.push(RetrievalCaseResult {
            id: case.id.clone(),
            retrieved_doc_ids: ranked_docs,
            recall_at_k: recall,
            precision_at_k: precision,
            mrr,
            ndcg_at_k: ndcg,
            hit,
        });
    }

    let n = cases.len() as f64;
    Ok(RetrievalSummary {
        total_cases: cases.len(),
        mean_recall_at_k: sum_recall / n,
        mean_precision_at_k: sum_prec / n,
        mean_mrr: sum_mrr / n,
        mean_ndcg_at_k: sum_ndcg / n,
        hit_rate: hits_count as f64 / n,
        cases: results,
    })
}
