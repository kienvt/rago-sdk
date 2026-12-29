#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! Rago Evaluation & Benchmark Harness (`rago-eval`).
//!
//! 100% model-agnostic quality evaluation for RAG, Dual-Layer Graph KB, Security/ACL Red-Teaming,
//! Citation Grounding, and pluggable LLM-as-a-Judge CI gates.

pub mod judge;
pub mod retrieval;
pub mod runner;
pub mod security;

pub use judge::{
    EvalCase, EvalJudge, ExactMatchJudge, JudgeScore, KeywordRubricJudge, LlmRubricJudge,
};
pub use retrieval::{RetrievalCase, RetrievalCaseResult, RetrievalSummary, evaluate_retrieval};
pub use runner::{EvalReport, GateViolation, QualityGate};
pub use security::{
    AclAuditReport, AclProbeCase, AclProbeResult, CitationCase, CitationReport,
    evaluate_acl_leakage, evaluate_citation_grounding,
};
