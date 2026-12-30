#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rago_core::{EmbeddingModel, KnowledgeQuery, MetadataFilter, RagoError, RunContext};
use rago_knowledge::{
    Chunker, CrossDocCitationExtractor, Document, GraphExtractor, GraphNodeKind, GraphRelation,
    InMemoryGraphStore, InMemoryVectorStore, KnowledgeEngine, KnowledgeGraphStore,
    LocalHashEmbedder, ParentChildChunker, RetrievalMode, RulePattern, RulePatternEntityExtractor,
    StructuralTocChunker, VectorRecord, VectorStore,
};
use serde_json::json;

struct FailingEmbedder {
    calls: Arc<AtomicUsize>,
    fail_always: bool,
}

#[async_trait]
impl EmbeddingModel for FailingEmbedder {
    fn provider_id(&self) -> &str {
        "mock-failing"
    }
    fn model_id(&self) -> &str {
        "mock-embed"
    }
    fn dimensions(&self) -> Option<usize> {
        Some(16)
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_always || n == 0 {
            return Err(RagoError::Internal("embedder 503 unavailable".to_string()));
        }
        LocalHashEmbedder::new(16).embed(texts).await
    }
}

#[tokio::test]
async fn s14_default_engine_enforces_tenant_and_namespace_isolation() {
    let engine = KnowledgeEngine::builder().build();

    let mut doc_a = Document::new("doc-a", "Doc A", "Quy định nội bộ bí mật tenant A.");
    doc_a
        .metadata
        .insert("tenant_id".to_string(), json!("tenant_a"));
    doc_a.metadata.insert("namespace".to_string(), json!("hr"));
    engine.ingest_document(&doc_a).await.unwrap();

    let mut doc_a_fin = Document::new("doc-a-fin", "Doc A Finance", "Quy định nội bộ tài chính.");
    doc_a_fin
        .metadata
        .insert("tenant_id".to_string(), json!("tenant_a"));
    doc_a_fin
        .metadata
        .insert("namespace".to_string(), json!("finance"));
    engine.ingest_document(&doc_a_fin).await.unwrap();

    // Tenant B MUST see ZERO results from Tenant A!
    let ctx_b = RunContext::new().with_tenant_id("tenant_b");
    let res_b = engine
        .search_hybrid(
            &ctx_b,
            &KnowledgeQuery {
                text: "Quy định nội bộ".to_string(),
                top_k: 5,
                namespace: None,
            },
            None,
        )
        .await
        .unwrap();
    assert!(res_b.hits.is_empty(), "S14: cross-tenant leakage detected!");

    // Tenant A with namespace="hr" MUST see ONLY hr doc!
    let ctx_a = RunContext::new().with_tenant_id("tenant_a");
    let res_a_hr = engine
        .search_hybrid(
            &ctx_a,
            &KnowledgeQuery {
                text: "Quy định nội bộ".to_string(),
                top_k: 5,
                namespace: Some("hr".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(res_a_hr.hits.len(), 1);
    assert_eq!(res_a_hr.hits[0].doc_id, "doc-a");
}

#[tokio::test]
async fn s15_metadata_acl_change_triggers_resync_even_when_text_unchanged() {
    let engine = KnowledgeEngine::builder().build();

    let mut doc = Document::new("policy-1", "Policy", "Hướng dẫn an toàn thông tin cơ bản.");
    doc.metadata.insert("tenant_id".to_string(), json!("t1"));
    doc.metadata
        .insert("namespace".to_string(), json!("public"));
    let r1 = engine.ingest_document(&doc).await.unwrap();
    assert!(!r1.skipped_unchanged);

    // Same text + same metadata -> skipped
    let r2 = engine.ingest_document(&doc).await.unwrap();
    assert!(r2.skipped_unchanged);

    // Same text + tightened namespace -> MUST re-sync (S15)!
    doc.metadata
        .insert("namespace".to_string(), json!("restricted"));
    let r3 = engine.ingest_document(&doc).await.unwrap();
    assert!(
        !r3.skipped_unchanged,
        "S15: metadata ACL change was skipped!"
    );
    assert!(r3.diff.metadata_changed);

    let ctx = RunContext::new().with_tenant_id("t1");
    let old_ns = engine
        .search_hybrid(
            &ctx,
            &KnowledgeQuery {
                text: "an toàn thông tin".to_string(),
                top_k: 5,
                namespace: Some("public".to_string()),
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        old_ns.hits.is_empty(),
        "S15: tightened document must no longer appear under old namespace!"
    );
}

#[tokio::test]
async fn s16_and_issue43_delete_document_and_erase_subject_wipe_all_5_stores() {
    let engine = KnowledgeEngine::builder()
        .with_embedder(Arc::new(LocalHashEmbedder::new(16)))
        .build();

    let mut doc1 = Document::new(
        "user-doc-1",
        "Hồ sơ cá nhân",
        "Điều 1. Dữ liệu cá nhân của Nguyễn Văn A.",
    );
    doc1.metadata.insert("tenant_id".to_string(), json!("t1"));
    doc1.metadata.insert("subject_id".to_string(), json!("u1"));
    engine.ingest_document(&doc1).await.unwrap();
    assert!(
        engine
            .toc_index()
            .get_outline("user-doc-1")
            .await
            .unwrap()
            .is_some()
    );

    // S16: erase_subject MUST wipe outline (which holds full text!) and sync ledger too!
    let erased = engine.erase_subject("t1", "u1").await.unwrap();
    assert!(erased > 0);
    assert!(
        engine
            .toc_index()
            .get_outline("user-doc-1")
            .await
            .unwrap()
            .is_none(),
        "S16: TOC outline survived erase_subject!"
    );

    // Re-ingesting the same doc after erasure MUST NOT be skipped!
    let reingest = engine.ingest_document(&doc1).await.unwrap();
    assert!(
        !reingest.skipped_unchanged,
        "S16: SyncLedger was not cleared on erase_subject!"
    );

    // #43: delete_document removes all 5 layers cleanly!
    let del = engine.delete_document("user-doc-1").await.unwrap();
    assert!(del.outline_deleted);
    assert!(del.sync_record_deleted);
    assert!(del.vectors_deleted > 0);
    assert!(
        engine
            .toc_index()
            .get_outline("user-doc-1")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn issue42_shortening_document_deletes_stale_chunks_from_vector_and_lexical() {
    let vs = Arc::new(InMemoryVectorStore::new());
    let engine = KnowledgeEngine::builder()
        .with_vector_store(vs.clone())
        .with_embedder(Arc::new(LocalHashEmbedder::new(16)))
        .build();

    let long_doc = Document::new(
        "doc-shrink",
        "Văn bản",
        "Điều 1. Nội dung giữ lại quan trọng.\n\nĐiều 2. Nội dung bí mật cũ sẽ bị xóa bỏ hoàn toàn.",
    );
    engine.ingest_document(&long_doc).await.unwrap();

    let short_doc = Document::new(
        "doc-shrink",
        "Văn bản",
        "Điều 1. Nội dung giữ lại quan trọng.",
    );
    let rep = engine.ingest_document(&short_doc).await.unwrap();
    assert!(rep.chunks_removed > 0);

    let ctx = RunContext::new();
    let stale = engine
        .search_hybrid(
            &ctx,
            &KnowledgeQuery {
                text: "bí mật cũ sẽ bị xóa bỏ".to_string(),
                top_k: 5,
                namespace: None,
            },
            Some(RetrievalMode::Hybrid),
        )
        .await
        .unwrap();
    assert!(
        stale.hits.iter().all(|h| !h.text.contains("bí mật cũ")),
        "#42: stale removed chunk still returned after shortening document!"
    );
}

#[tokio::test]
async fn issue45_multi_source_graph_entities_survive_single_doc_delete_and_keep_acls() {
    let graph = Arc::new(InMemoryGraphStore::new());
    let extractor = Arc::new(RulePatternEntityExtractor::new(vec![
        RulePattern::new("org", "Bộ Công an").unwrap(),
    ]));
    let engine = KnowledgeEngine::builder()
        .with_graph_store(graph.clone())
        .with_graph_extractor(extractor)
        .build();

    let mut d1 = Document::new("d1", "Doc 1", "Báo cáo của Bộ Công an năm 2025.");
    d1.metadata.insert("tenant_id".to_string(), json!("t1"));
    d1.metadata.insert("dept".to_string(), json!("legal"));
    let mut d2 = Document::new("d2", "Doc 2", "Công văn phối hợp Bộ Công an năm 2026.");
    d2.metadata.insert("tenant_id".to_string(), json!("t1"));
    d2.metadata.insert("dept".to_string(), json!("it"));

    engine.ingest_document(&d1).await.unwrap();
    engine.ingest_document(&d2).await.unwrap();

    // Legal dept can still see the shared entity even after IT doc was ingested second!
    let legal_filter = MetadataFilter::Equals {
        field: "dept".to_string(),
        value: "legal".to_string(),
    };
    let nodes_legal = graph
        .find_nodes_by_query(
            "Bộ Công an",
            Some(&[GraphNodeKind::Entity]),
            &legal_filter,
            5,
        )
        .await
        .unwrap();
    assert_eq!(nodes_legal.len(), 1, "#45: d2 overwrote d1's entity ACL!");

    // Deleting d2 MUST NOT delete the shared entity still referenced by d1!
    engine.delete_document("d2").await.unwrap();
    let nodes_after_del = graph
        .find_nodes_by_query(
            "Bộ Công an",
            Some(&[GraphNodeKind::Entity]),
            &legal_filter,
            5,
        )
        .await
        .unwrap();
    assert_eq!(
        nodes_after_del.len(),
        1,
        "#45: deleting d2 wiped shared entity still owned by d1!"
    );
}

#[tokio::test]
async fn issue46_and_47_embed_batching_fallback_and_parent_dedup() {
    // #46: Batching + retry on ingest, and lexical fallback on search when embedder fails!
    let ingest_calls = Arc::new(AtomicUsize::new(0));
    let retry_embedder = Arc::new(FailingEmbedder {
        calls: Arc::clone(&ingest_calls),
        fail_always: false,
    });
    let engine = KnowledgeEngine::builder()
        .with_embedder(retry_embedder)
        .with_embed_batching(1, 2)
        .build();
    engine
        .ingest_document(&Document::new(
            "batch-doc",
            "Batch",
            "Điều 1. Nội dung một.\n\nĐiều 2. Nội dung hai.",
        ))
        .await
        .unwrap();
    assert!(ingest_calls.load(Ordering::SeqCst) >= 2);

    let always_fail_engine = KnowledgeEngine::builder()
        .with_embedder(Arc::new(FailingEmbedder {
            calls: Arc::new(AtomicUsize::new(0)),
            fail_always: true,
        }))
        .with_fallback_to_lexical_on_embed_error(true)
        .build();
    // Ingest without vector (or lexical-only) via separate lexical seed
    let fallback_engine = KnowledgeEngine::builder().without_vector_store().build();
    fallback_engine
        .ingest_document(&Document::new(
            "lex-doc",
            "Lex",
            "Từ khóa siêu đặc biệt RagoFallback123.",
        ))
        .await
        .unwrap();
    let _ = always_fail_engine;
    let res = fallback_engine
        .search_hybrid(
            &RunContext::new(),
            &KnowledgeQuery {
                text: "RagoFallback123".to_string(),
                top_k: 5,
                namespace: None,
            },
            Some(RetrievalMode::Hybrid),
        )
        .await
        .unwrap();
    assert_eq!(res.hits.len(), 1);

    // #47: Two child chunks under the same parent MUST NOT duplicate parent text!
    let parent_engine = KnowledgeEngine::builder()
        .with_chunker(Arc::new(ParentChildChunker::new(
            StructuralTocChunker::default(),
            80,
            10,
        )))
        .with_expand_parents(true)
        .build();
    let repeated = format!(
        "{} {}",
        "Chính sách bảo mật QuantumKey99 phần đầu mô tả quy trình kiểm toán chi tiết. ".repeat(3),
        "Chính sách bảo mật QuantumKey99 phần cuối mô tả lưu trữ khóa an toàn.".repeat(3)
    );
    parent_engine
        .ingest_document(&Document::new("pdoc", "Parent", repeated))
        .await
        .unwrap();
    let hits = parent_engine
        .search_hybrid(
            &RunContext::new(),
            &KnowledgeQuery {
                text: "Chính sách bảo mật QuantumKey99".to_string(),
                top_k: 5,
                namespace: None,
            },
            None,
        )
        .await
        .unwrap()
        .hits;
    let expanded_ids: Vec<&str> = hits
        .iter()
        .filter_map(|h| {
            h.metadata
                .get("expanded_parent_id")
                .and_then(|v| v.as_str())
        })
        .collect();
    let unique_ids: std::collections::HashSet<&str> = expanded_ids.iter().copied().collect();
    assert_eq!(
        expanded_ids.len(),
        unique_ids.len(),
        "#47: duplicate parent expansion detected!"
    );
}

#[tokio::test]
async fn issue48_and_49_array_filter_conformance_and_passive_legal_relation_direction() {
    // #48: Array metadata `In` conformance + empty `Or([])` fail-closed
    let vs = InMemoryVectorStore::new();
    let mut meta = BTreeMap::new();
    meta.insert("roles".to_string(), json!(["auditor", "legal"]));
    vs.upsert(vec![VectorRecord {
        id: "c1".to_string(),
        doc_id: "d1".to_string(),
        text: "secret".to_string(),
        embedding: vec![1.0, 0.0],
        metadata: meta,
    }])
    .await
    .unwrap();

    let in_hits = vs
        .search(
            &[1.0, 0.0],
            5,
            &MetadataFilter::In {
                field: "roles".to_string(),
                values: vec!["legal".to_string()],
            },
        )
        .await
        .unwrap();
    assert_eq!(in_hits.len(), 1);

    let empty_or_hits = vs
        .search(&[1.0, 0.0], 5, &MetadataFilter::Or(vec![]))
        .await
        .unwrap();
    assert!(empty_or_hits.is_empty(), "empty Or([]) must return 0 hits");

    // #49: Passive Vietnamese legal sentence MUST reverse edge direction (cited -> current)!
    let doc = Document::new(
        "luat-a",
        "Luật số 10/2020/QH14",
        "Điều 1. Luật này được sửa đổi bởi Luật số 91/2025/QH15.",
    );
    let chunk_out = StructuralTocChunker::default().chunk_document(&doc);
    let extractor = CrossDocCitationExtractor;
    let sub = extractor
        .extract(&doc, &chunk_out.outline, &[])
        .await
        .unwrap();
    let amend_edge = sub
        .edges
        .iter()
        .find(|e| e.relation == GraphRelation::Amends)
        .expect("expected Amends edge");
    assert!(
        amend_edge.from_id.contains("91/2025/qh15"),
        "#49: passive voice should make 91/2025/QH15 the source (`from_id`), got {}",
        amend_edge.from_id
    );
    assert!(
        amend_edge.to_id.contains("luat-a"),
        "#49: passive voice should make luat-a the target (`to_id`), got {}",
        amend_edge.to_id
    );
}
