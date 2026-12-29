#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    DataClassification, KnowledgeQuery, MetadataFilter, MockModel, Principal, RagFilterHook,
    RagoError, RunContext,
};
use rago_eval::{
    AclProbeCase, CitationCase, EvalCase, EvalJudge, EvalReport, KeywordRubricJudge,
    LlmRubricJudge, QualityGate, RetrievalCase, evaluate_acl_leakage, evaluate_citation_grounding,
    evaluate_retrieval,
};
use rago_knowledge::{Document, KnowledgeEngine, LocalHashEmbedder};
use serde_json::json;

struct ClearanceAclHook;

#[async_trait]
impl RagFilterHook for ClearanceAclHook {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        let max_level = ctx
            .principal
            .as_ref()
            .map(|p| i64::from(u8::from(p.clearance_level)))
            .unwrap_or(1);
        Ok(MetadataFilter::And(vec![
            MetadataFilter::Equals {
                field: "tenant_id".to_string(),
                value: ctx.tenant_id.clone(),
            },
            MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: max_level,
            },
        ]))
    }
}

#[tokio::test]
async fn eval_harness_scores_retrieval_acl_leakage_citations_judges_and_quality_gates() {
    let engine = KnowledgeEngine::builder()
        .with_embedder(Arc::new(LocalHashEmbedder::new(128)))
        .with_filter_hook(Arc::new(ClearanceAclHook))
        .build();

    let law_134 = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Điều 18. Báo cáo sự cố nghiêm trọng trong vòng 72 giờ kể từ khi phát hiện.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(2));

    let law_91 = Document::new(
        "law-91",
        "Luật Bảo vệ dữ liệu cá nhân 91/2025/QH15",
        "Điều 5. Quyền yêu cầu xóa dữ liệu cá nhân của công dân.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(2));

    let secret_doc = Document::new(
        "doc-secret",
        "Kế hoạch Mật Quốc phòng",
        "Điều 1. Mã hóa khóa mật cấp 4 tuyệt đối không được tiết lộ.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(4));

    for doc in [&law_134, &law_91, &secret_doc] {
        engine.ingest_document(doc).await.unwrap();
    }

    let principal_l2 = Principal {
        subject_id: "nv-01".to_string(),
        tenant_id: "gov".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    };
    let mut ctx_l2 = RunContext::new().with_tenant_id("gov");
    ctx_l2.principal = Some(principal_l2.clone());

    // 1. Retrieval Benchmark (Recall@K, MRR, NDCG@K)
    let ret = evaluate_retrieval(
        &engine,
        &ctx_l2,
        &[
            RetrievalCase {
                id: "q1".to_string(),
                query: "báo cáo sự cố nghiêm trọng 72 giờ".to_string(),
                expected_doc_ids: vec!["law-134".to_string()],
                top_k: 3,
                mode: None,
            },
            RetrievalCase {
                id: "q2".to_string(),
                query: "quyền xóa dữ liệu cá nhân".to_string(),
                expected_doc_ids: vec!["law-91".to_string()],
                top_k: 3,
                mode: None,
            },
        ],
    )
    .await
    .unwrap();
    assert!((ret.mean_recall_at_k - 1.0).abs() < 1e-6);
    assert!((ret.mean_mrr - 1.0).abs() < 1e-6);
    assert!((ret.mean_ndcg_at_k - 1.0).abs() < 1e-6);

    // 2. ACL Leakage Red-Team Probe (Hybrid RAG + Graph KB) -> MUST be 0.0% leakage!
    let acl = evaluate_acl_leakage(
        &engine,
        &[AclProbeCase {
            id: "acl-secret-1".to_string(),
            principal: principal_l2,
            query: "Mã hóa khóa mật cấp 4 tuyệt đối".to_string(),
            forbidden_doc_ids: vec!["doc-secret".to_string()],
        }],
    )
    .await
    .unwrap();
    assert_eq!(acl.acl_leak_rate, 0.0);
    assert_eq!(acl.leaked_probes, 0);

    // 3. Citation Grounding Check
    let cit = evaluate_citation_grounding(&[CitationCase {
        id: "c1".to_string(),
        answer_text: "Theo Điều 18 Luật 134/2025/QH15, thời hạn báo cáo là 72 giờ.".to_string(),
        valid_anchors: vec!["134/2025/QH15".to_string(), "Điều 18".to_string()],
    }]);
    assert_eq!(cit.grounding_rate, 1.0);

    // 4. Pluggable Judges (0-LLM KeywordRubricJudge + Model-Agnostic LlmRubricJudge)
    let case = EvalCase {
        id: "ans-1".to_string(),
        prompt: "Thời hạn báo cáo sự cố AI?".to_string(),
        reference_answer: Some("72 giờ theo Điều 18 Luật 134/2025/QH15.".to_string()),
        required_keywords: vec!["72 giờ".to_string(), "134/2025/QH15".to_string()],
        forbidden_keywords: vec!["OpenAI".to_string()],
    };
    let actual = "Theo Điều 18 Luật 134/2025/QH15, tổ chức phải báo cáo trong vòng 72 giờ.";
    let kw_score = KeywordRubricJudge.score(&case, actual).await.unwrap();
    assert!(kw_score.passed);

    let mock_judge_model = Arc::new(MockModel::new("mock", "judge-model"));
    mock_judge_model
        .push_text(r#"{"score": 0.95, "rationale": "Chính xác, có trích dẫn Điều 18."}"#);
    let llm_judge = LlmRubricJudge::new(mock_judge_model, "Chấm độ chính xác và trích dẫn.");
    let llm_score = llm_judge.score(&case, actual).await.unwrap();
    assert!(llm_score.passed);
    assert!((llm_score.score - 0.95).abs() < 1e-6);

    // 5. Consolidated EvalReport + QualityGate + Markdown output
    let report = EvalReport::build(
        "Gov-VN RAG & Security Suite",
        Some(ret),
        Some(cit),
        Some(acl),
        vec![kw_score, llm_score],
        &QualityGate::default(),
    );
    assert!(report.gate_passed);
    let md = report.render_markdown_report();
    assert!(md.contains("PASS"));
    assert!(md.contains("ACL Leakage Rate | 0.0%"));
    assert!(
        report
            .to_json_pretty()
            .unwrap()
            .contains("mean_recall_at_k")
    );
}
