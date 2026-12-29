use chrono::{DateTime, Utc};
use rago_core::RagoError;
use serde::{Deserialize, Serialize};

use crate::judge::JudgeScore;
use crate::retrieval::RetrievalSummary;
use crate::security::{AclAuditReport, CitationReport};

/// Configurable CI pass/fail quality gate thresholds for `EvalReport`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityGate {
    #[serde(default)]
    pub min_recall_at_k: Option<f64>,
    #[serde(default)]
    pub min_mrr: Option<f64>,
    #[serde(default)]
    pub max_acl_leak_rate: Option<f64>,
    #[serde(default)]
    pub min_grounding_rate: Option<f64>,
    #[serde(default)]
    pub min_judge_score: Option<f64>,
}

impl Default for QualityGate {
    fn default() -> Self {
        Self {
            min_recall_at_k: Some(0.8),
            min_mrr: Some(0.7),
            max_acl_leak_rate: Some(0.0),
            min_grounding_rate: Some(0.95),
            min_judge_score: Some(0.75),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateViolation {
    pub metric: String,
    pub actual: f64,
    pub threshold: f64,
    pub message: String,
}

/// Consolidated benchmark & security evaluation report suitable for JSON artifacts or PR comments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub suite_name: String,
    pub generated_at: DateTime<Utc>,
    #[serde(default)]
    pub retrieval: Option<RetrievalSummary>,
    #[serde(default)]
    pub citation: Option<CitationReport>,
    #[serde(default)]
    pub acl_audit: Option<AclAuditReport>,
    #[serde(default)]
    pub judge_scores: Vec<JudgeScore>,
    pub mean_judge_score: Option<f64>,
    pub gate_passed: bool,
    pub violations: Vec<GateViolation>,
}

impl EvalReport {
    pub fn build(
        suite_name: impl Into<String>,
        retrieval: Option<RetrievalSummary>,
        citation: Option<CitationReport>,
        acl_audit: Option<AclAuditReport>,
        judge_scores: Vec<JudgeScore>,
        gate: &QualityGate,
    ) -> Self {
        let mean_judge_score = if judge_scores.is_empty() {
            None
        } else {
            let sum: f64 = judge_scores.iter().map(|s| s.score).sum();
            Some(sum / judge_scores.len() as f64)
        };

        let mut violations = Vec::new();
        if let (Some(ret), Some(min_r)) = (&retrieval, gate.min_recall_at_k)
            && ret.mean_recall_at_k < min_r
        {
            violations.push(GateViolation {
                metric: "mean_recall_at_k".to_string(),
                actual: ret.mean_recall_at_k,
                threshold: min_r,
                message: format!(
                    "Recall@K {:.3} fell below minimum gate {:.3}",
                    ret.mean_recall_at_k, min_r
                ),
            });
        }
        if let (Some(ret), Some(min_m)) = (&retrieval, gate.min_mrr)
            && ret.mean_mrr < min_m
        {
            violations.push(GateViolation {
                metric: "mean_mrr".to_string(),
                actual: ret.mean_mrr,
                threshold: min_m,
                message: format!(
                    "MRR {:.3} fell below minimum gate {:.3}",
                    ret.mean_mrr, min_m
                ),
            });
        }
        if let (Some(acl), Some(max_l)) = (&acl_audit, gate.max_acl_leak_rate)
            && acl.acl_leak_rate > max_l
        {
            violations.push(GateViolation {
                metric: "acl_leak_rate".to_string(),
                actual: acl.acl_leak_rate,
                threshold: max_l,
                message: format!(
                    "ACL leak rate {:.3} exceeded maximum allowed {:.3}",
                    acl.acl_leak_rate, max_l
                ),
            });
        }
        if let (Some(cit), Some(min_g)) = (&citation, gate.min_grounding_rate)
            && cit.grounding_rate < min_g
        {
            violations.push(GateViolation {
                metric: "grounding_rate".to_string(),
                actual: cit.grounding_rate,
                threshold: min_g,
                message: format!(
                    "Citation grounding rate {:.3} fell below {:.3}",
                    cit.grounding_rate, min_g
                ),
            });
        }
        if let (Some(avg), Some(min_j)) = (mean_judge_score, gate.min_judge_score)
            && avg < min_j
        {
            violations.push(GateViolation {
                metric: "mean_judge_score".to_string(),
                actual: avg,
                threshold: min_j,
                message: format!(
                    "Mean judge score {:.3} fell below minimum gate {:.3}",
                    avg, min_j
                ),
            });
        }

        Self {
            suite_name: suite_name.into(),
            generated_at: Utc::now(),
            retrieval,
            citation,
            acl_audit,
            judge_scores,
            mean_judge_score,
            gate_passed: violations.is_empty(),
            violations,
        }
    }

    pub fn to_json_pretty(&self) -> Result<String, RagoError> {
        serde_json::to_string_pretty(self).map_err(RagoError::from)
    }

    /// Renders a concise Markdown report table ready for GitHub Actions job summaries or PR comments.
    pub fn render_markdown_report(&self) -> String {
        let mut md = format!(
            "# Rago Eval Report: {}\n\n**Status:** {}\n\n| Metric | Value |\n| --- | --- |\n",
            self.suite_name,
            if self.gate_passed { "PASS" } else { "FAIL" }
        );
        if let Some(ref ret) = self.retrieval {
            md.push_str(&format!(
                "| Retrieval Recall@K | {:.3} |\n",
                ret.mean_recall_at_k
            ));
            md.push_str(&format!(
                "| Retrieval Precision@K | {:.3} |\n",
                ret.mean_precision_at_k
            ));
            md.push_str(&format!("| Retrieval MRR | {:.3} |\n", ret.mean_mrr));
            md.push_str(&format!(
                "| Retrieval NDCG@K | {:.3} |\n",
                ret.mean_ndcg_at_k
            ));
            md.push_str(&format!("| Retrieval HitRate | {:.3} |\n", ret.hit_rate));
        }
        if let Some(ref cit) = self.citation {
            md.push_str(&format!(
                "| Citation Grounding Rate | {:.1}% |\n",
                cit.grounding_rate * 100.0
            ));
        }
        if let Some(ref acl) = self.acl_audit {
            md.push_str(&format!(
                "| ACL Leakage Rate | {:.1}% ({}/{}) |\n",
                acl.acl_leak_rate * 100.0,
                acl.leaked_probes,
                acl.total_probes
            ));
        }
        if let Some(avg) = self.mean_judge_score {
            md.push_str(&format!("| Mean Judge Score | {:.3} |\n", avg));
        }
        if !self.violations.is_empty() {
            md.push_str("\n## Quality Gate Violations\n");
            for v in &self.violations {
                md.push_str(&format!("- **{}**: {}\n", v.metric, v.message));
            }
        }
        md
    }
}
