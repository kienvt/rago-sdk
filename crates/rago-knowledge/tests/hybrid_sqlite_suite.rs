#![cfg(feature = "sqlite")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{
    DataClassification, KnowledgeQuery, MetadataFilter, Principal, RagFilterHook, RagoError,
    RunContext,
};
use rago_knowledge::{
    ContentCipher, Document, HttpReranker, KnowledgeEngine, LocalHashEmbedder, ParentChildChunker,
    Reranker, RetrievalMode, SearchHit, SqliteGraphStore, SqliteHybridStore, StructuralTocChunker,
};
use serde_json::json;
use tempfile::tempdir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct ClearanceAclHook;

#[async_trait]
impl RagFilterHook for ClearanceAclHook {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        let mut clauses = vec![MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: ctx.tenant_id.clone(),
        }];
        let max_level = ctx
            .principal
            .as_ref()
            .map(|p| i64::from(u8::from(p.clearance_level)))
            .unwrap_or(1);
        clauses.push(MetadataFilter::LteInt {
            field: "clearance_level".to_string(),
            value: max_level,
        });
        Ok(MetadataFilter::And(clauses))
    }
}

/// Simple reversible XOR+hex application-layer cipher for verifying `ContentCipher` hook.
struct TestPrefixCipher;

impl ContentCipher for TestPrefixCipher {
    fn encrypt(&self, plaintext: &str) -> Result<String, RagoError> {
        Ok(format!("ENC::{plaintext}"))
    }
    fn decrypt(&self, ciphertext: &str) -> Result<String, RagoError> {
        Ok(ciphertext
            .strip_prefix("ENC::")
            .unwrap_or(ciphertext)
            .to_string())
    }
}

#[tokio::test]
async fn sqlite_hybrid_store_enforces_prefilter_acl_on_both_fts5_and_vector_and_parent_expansion() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("hybrid_kb.sqlite");
    let db_url = format!("sqlite://{}", db_path.display());

    let hybrid = Arc::new(
        SqliteHybridStore::connect_with_options(&db_url, None, Arc::new(TestPrefixCipher))
            .await
            .unwrap(),
    );
    let graph = Arc::new(
        SqliteGraphStore::from_pool(hybrid.pool().clone())
            .await
            .unwrap(),
    );

    let chunker = Arc::new(ParentChildChunker::new(
        StructuralTocChunker::new(1500, 0),
        100,
        15,
    ));

    let engine = KnowledgeEngine::builder()
        .with_chunker(chunker)
        .with_lexical_index(hybrid.clone())
        .with_vector_store(hybrid.clone())
        .with_toc_index(hybrid.clone())
        .with_sync_ledger(hybrid.clone())
        .with_graph_store(graph)
        .with_embedder(Arc::new(LocalHashEmbedder::new(128)))
        .with_filter_hook(Arc::new(ClearanceAclHook))
        .build();

    let secret_doc = Document::new(
        "doc-secret-l4",
        "Đề án Mật Mã hóa Lõi",
        "Điều 1. Quy trình mã hóa khóa mật cấp 4 tuyệt đối không được tiết lộ ra ngoài.",
    )
    .with_meta("tenant_id", json!("ministry"))
    .with_meta("clearance_level", json!(4))
    .with_meta("data_classification", json!(4))
    .with_meta("subject_id", json!("subj-secret"));

    let internal_doc = Document::new(
        "doc-internal-l2",
        "Hướng dẫn Luật AI 134/2025/QH15",
        "Điều 18. Báo cáo sự cố nghiêm trọng\nMọi sự cố AI rủi ro cao phải báo cáo trong vòng 72 giờ kể từ khi phát hiện. Quy trình xử lý gồm 3 bước: cô lập, ghi nhận nhật ký bất biến, và thông báo cơ quan chủ quản.",
    )
    .with_meta("tenant_id", json!("ministry"))
    .with_meta("clearance_level", json!(2))
    .with_meta("data_classification", json!(2))
    .with_meta("subject_id", json!("subj-citizen-1"));

    engine.ingest_document(&secret_doc).await.unwrap();
    engine.ingest_document(&internal_doc).await.unwrap();

    // Principal Level-2 queries the EXACT secret phrase on BOTH FTS5 (LexicalOnly) and VectorOnly!
    let mut ctx_l2 = RunContext::new().with_tenant_id("ministry");
    ctx_l2.principal = Some(Principal {
        subject_id: "nv-02".to_string(),
        tenant_id: "ministry".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    });

    let q_secret = KnowledgeQuery {
        text: "Quy trình mã hóa khóa mật cấp 4 tuyệt đối".to_string(),
        top_k: 5,
        namespace: None,
    };

    let lex_res = engine
        .search_hybrid(&ctx_l2, &q_secret, Some(RetrievalMode::LexicalOnly))
        .await
        .unwrap();
    assert!(
        lex_res.hits.iter().all(|h| h.doc_id != "doc-secret-l4"),
        "SQLite FTS5 MUST pre-filter out Level-4 secret doc!"
    );

    let vec_res = engine
        .search_hybrid(&ctx_l2, &q_secret, Some(RetrievalMode::VectorOnly))
        .await
        .unwrap();
    assert!(
        vec_res.hits.iter().all(|h| h.doc_id != "doc-secret-l4"),
        "SQLite Vector MUST pre-filter out Level-4 secret doc!"
    );

    // Level-2 principal CAN search internal doc, gets Parent Expansion (full Điều 18 text),
    // and High-Water Mark classification = Level2Internal!
    let internal_res = engine
        .search_hybrid(
            &ctx_l2,
            &KnowledgeQuery {
                text: "báo cáo sự cố 72 giờ".to_string(),
                top_k: 3,
                namespace: None,
            },
            Some(RetrievalMode::Hybrid),
        )
        .await
        .unwrap();
    assert!(!internal_res.hits.is_empty());
    assert_eq!(internal_res.hits[0].doc_id, "doc-internal-l2");
    assert_eq!(
        internal_res.max_classification,
        Some(DataClassification::Level2Internal)
    );
    assert!(
        internal_res.hits[0]
            .metadata
            .contains_key("expanded_parent_id"),
        "ParentChildChunker hit should expand to full parent section!"
    );
    assert!(internal_res.hits[0].text.contains("nhật ký bất biến"));

    // Level-4 principal CAN retrieve the secret document
    let mut ctx_l4 = ctx_l2.clone();
    ctx_l4.principal.as_mut().unwrap().clearance_level = DataClassification::Level4Secret;
    let l4_res = engine
        .search_hybrid(&ctx_l4, &q_secret, Some(RetrievalMode::Hybrid))
        .await
        .unwrap();
    assert_eq!(l4_res.hits[0].doc_id, "doc-secret-l4");

    // Right-to-Erasure wipes chunks + FTS5 + vectors + graph nodes for subj-citizen-1
    let erased = engine
        .erase_subject("ministry", "subj-citizen-1")
        .await
        .unwrap();
    assert!(erased >= 2);
    let after_erase = engine
        .search_hybrid(
            &ctx_l2,
            &KnowledgeQuery {
                text: "báo cáo sự cố 72 giờ".to_string(),
                top_k: 3,
                namespace: None,
            },
            Some(RetrievalMode::Hybrid),
        )
        .await
        .unwrap();
    assert!(after_erase.hits.is_empty());
}

#[tokio::test]
async fn zero_model_sqlite_preset_works_without_any_embedder_or_llm() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("zero_model.sqlite");
    let engine = KnowledgeEngine::zero_model_sqlite(&db_path.to_string_lossy())
        .await
        .unwrap();

    let doc = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Chương I. Quy định chung\nĐiều 1. Phạm vi.\nĐiều 18. Báo cáo sự cố 72 giờ cho hệ thống AI rủi ro cao.",
    );
    let report = engine.ingest_document(&doc).await.unwrap();
    assert_eq!(report.chunks_embedded, 0);
    assert!(report.toc_nodes >= 3);

    let ctx = RunContext::new();
    let res = engine
        .search_hybrid(
            &ctx,
            &KnowledgeQuery {
                text: "sự cố 72 giờ".to_string(),
                top_k: 3,
                namespace: None,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!res.hits.is_empty());
    assert!(res.hits[0].text.contains("72 giờ"));
}

#[tokio::test]
async fn http_reranker_wiremock_reorders_and_supports_fail_open() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/rerank"))
        .and(header("authorization", "Bearer test-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                { "index": 1, "relevance_score": 0.97 },
                { "index": 0, "relevance_score": 0.42 }
            ]
        })))
        .mount(&server)
        .await;

    let reranker = HttpReranker::new(format!("{}/v1/rerank", server.uri()), "custom-reranker-v1")
        .unwrap()
        .with_api_key("test-secret-key");

    let hits = vec![
        SearchHit {
            id: "c0".to_string(),
            doc_id: "d0".to_string(),
            text: "Less relevant".to_string(),
            score: 0.9,
            metadata: Default::default(),
        },
        SearchHit {
            id: "c1".to_string(),
            doc_id: "d1".to_string(),
            text: "Most relevant exact match".to_string(),
            score: 0.5,
            metadata: Default::default(),
        },
    ];

    let reordered = reranker
        .rerank("exact match", hits.clone(), 2)
        .await
        .unwrap();
    assert_eq!(reordered[0].id, "c1");
    assert!((reordered[0].score - 0.97).abs() < 1e-4);

    // Fail-open degradation when reranker returns HTTP 500
    let failing_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/rerank"))
        .respond_with(ResponseTemplate::new(500).set_body_string("INTERNAL_VENDOR_STACKTRACE"))
        .mount(&failing_server)
        .await;

    let strict_rr = HttpReranker::new(format!("{}/v1/rerank", failing_server.uri()), "m1").unwrap();
    let err = strict_rr.rerank("q", hits.clone(), 2).await.unwrap_err();
    assert!(!err.to_string().contains("INTERNAL_VENDOR_STACKTRACE"));

    let fail_open_rr = strict_rr.with_fail_open(true);
    let fallback = fail_open_rr.rerank("q", hits, 1).await.unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].id, "c0");
}
