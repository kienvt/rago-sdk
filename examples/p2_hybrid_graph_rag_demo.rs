#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Phase 2 Offline Demo — Model-Agnostic Hybrid RAG (SQLite FTS5 + Vector + RRF + Parent Expansion),
//! Document TOC Tree Navigation, Dual-Layer Knowledge Graph (StubTarget auto-resolution & Legal Impact),
//! Strict Pre-Filtered ACL, Right-to-Erasure, and `KbMcpServer` JSON-RPC Bridge.
//!
//! Run with: `cargo run -p rago-examples --bin p2_hybrid_graph_rag_demo`

use std::sync::Arc;

use async_trait::async_trait;
use rago::{
    DataClassification, Document, FnPiiMasker, GraphQueryMode, GraphQueryRequest, KbMcpServer,
    KnowledgeEngine, KnowledgeQuery, LocalHashEmbedder, MetadataFilter, ParentChildChunker,
    Principal, RagFilterHook, RagoError, RetrievalMode, RunContext, SqliteGraphStore,
    SqliteHybridStore, StructuralTocChunker,
};
use serde_json::json;
use tempfile::tempdir;

/// Demo Doc-ACL Pre-Filter enforcing `tenant_id` and `clearance_level <= principal.clearance_level`.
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Rago SDK Phase 2: Model-Agnostic Hybrid RAG + TOC + Dual-Layer Graph KB ===\n");

    // 1. Single-file Local-First SQLite (FTS5 + Vector BLOB + TOC + SyncLedger + Recursive CTE Graph)
    let dir = tempdir()?;
    let db_path = dir.path().join("rago_kb_demo.sqlite");
    let db_url = format!("sqlite://{}", db_path.display());

    let hybrid = Arc::new(SqliteHybridStore::connect(&db_url).await?);
    let graph = Arc::new(SqliteGraphStore::from_pool(hybrid.pool().clone()).await?);
    let chunker = Arc::new(ParentChildChunker::new(
        StructuralTocChunker::new(1200, 0),
        140,
        20,
    ));

    let engine = Arc::new(
        KnowledgeEngine::builder()
            .with_chunker(chunker)
            .with_lexical_index(hybrid.clone())
            .with_vector_store(hybrid.clone())
            .with_toc_index(hybrid.clone())
            .with_sync_ledger(hybrid)
            .with_graph_store(graph)
            .with_embedder(Arc::new(LocalHashEmbedder::new(128)))
            .with_filter_hook(Arc::new(ClearanceAclHook))
            .build(),
    );

    // 2. Ingest Decree & Circular FIRST (before Law 134 exists!) to prove StubTarget auto-resolution.
    let decree_142 = Document::new(
        "decree-142",
        "Nghị định 142/2026/NĐ-CP",
        "Chương I. Quy định chung\nĐiều 1. Phạm vi\nNghị định này quy định chi tiết và hướng dẫn thi hành Luật 134/2025/QH15 về quản trị trí tuệ nhân tạo.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(2))
    .with_meta("data_classification", json!(2));

    let circular_05 = Document::new(
        "circular-05",
        "Thông tư 05/2026/TT-BCA",
        "Điều 2. Sửa đổi thời hạn báo cáo\nSửa đổi, bổ sung Điều 18 Luật 134/2025/QH15: rút ngắn thời hạn báo cáo sự cố đặc biệt nghiêm trọng từ 72 giờ xuống 24 giờ.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(2))
    .with_meta("data_classification", json!(2));

    let law_134 = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Chương I. Quy định chung\nĐiều 1. Phạm vi điều chỉnh\nLuật này quy định quản trị hệ thống AI.\n\nChương II. Quản lý rủi ro AI\nĐiều 18. Báo cáo sự cố nghiêm trọng\nTổ chức vận hành hệ thống AI rủi ro cao phải báo cáo sự cố nghiêm trọng trong vòng 72 giờ kể từ khi phát hiện và lưu nhật ký kiểm toán bất biến.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(2))
    .with_meta("data_classification", json!(2));

    let secret_doc = Document::new(
        "secret-plan",
        "Kế hoạch Mật Mã hóa Lõi",
        "Điều 1. Bảo mật cấp 4\nQuy trình quản lý khóa mật cấp 4 tuyệt đối không được truy xuất bởi chuyên viên cấp 2. Liên hệ: admin@secret.gov.vn.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("clearance_level", json!(4))
    .with_meta("data_classification", json!(4))
    .with_meta("subject_id", json!("citizen-demo"));

    for doc in [&decree_142, &circular_05, &law_134, &secret_doc] {
        let rep = engine.ingest_document(doc).await?;
        println!(
            "[Ingest] {} -> chunks={}, embedded={}, toc_nodes={}, graph_edges={}",
            rep.doc_id, rep.total_chunks, rep.chunks_embedded, rep.toc_nodes, rep.graph_edges
        );
    }

    // Re-ingest unchanged law_134 to verify blake3 incremental sync skips re-embedding
    let repeat = engine.ingest_document(&law_134).await?;
    println!(
        "[Sync Check] Re-ingest {} -> skipped_unchanged={}, embedded={}\n",
        repeat.doc_id, repeat.skipped_unchanged, repeat.chunks_embedded
    );

    // 3. Inspect Compact TOC (PageIndex Tree Navigation)
    let mut ctx_l2 = RunContext::new().with_tenant_id("gov");
    ctx_l2.principal = Some(Principal {
        subject_id: "chuyen-vien-01".to_string(),
        tenant_id: "gov".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    });

    if let Some(outline) = engine
        .get_authorized_outline(&ctx_l2, "134/2025/QH15")
        .await?
    {
        println!(
            "[1. Document TOC (0 LLM)]\n{}",
            outline.render_compact_toc()
        );
    }

    // 4. Hybrid + Graph Search with Parent Expansion
    let search_res = engine
        .search_hybrid(
            &ctx_l2,
            &KnowledgeQuery {
                text: "thời hạn báo cáo sự cố 72 giờ Điều 18".to_string(),
                top_k: 3,
                namespace: None,
            },
            Some(RetrievalMode::HybridGraph),
        )
        .await?;
    println!(
        "[2. Hybrid + Graph Search] {} hits, max_classification={:?}",
        search_res.hits.len(),
        search_res.max_classification
    );
    if let Some(top) = search_res.hits.first() {
        println!(
            "    Top #1: doc={} | expanded_parent={}\n    Text: {}\n",
            top.doc_id,
            top.metadata.contains_key("expanded_parent_id"),
            top.text
        );
    }

    // 5. Graph KB Legal Impact Analysis ("Điều 18 bị văn bản nào sửa đổi / hướng dẫn?")
    let impact = engine
        .query_graph(
            &ctx_l2,
            &GraphQueryRequest {
                mode: GraphQueryMode::Impact,
                query: "law-134".to_string(),
                target: None,
                max_hops: 2,
                limit: 20,
            },
        )
        .await?;
    println!(
        "[3. Graph KB Impact Analysis on Law 134/2025/QH15]\n{}",
        impact.summary_text
    );

    // 6. Strict Pre-Filter ACL check (Level-2 CANNOT see Level-4 secret doc on FTS5 or Vector!)
    let leak_check = engine
        .search_hybrid(
            &ctx_l2,
            &KnowledgeQuery {
                text: "khóa mật cấp 4 tuyệt đối".to_string(),
                top_k: 5,
                namespace: None,
            },
            Some(RetrievalMode::Hybrid),
        )
        .await?;
    println!(
        "[4. Pre-Filter ACL Check] Level-2 query for Level-4 secret -> hits={} (secret blocked!)",
        leak_check.hits.len()
    );
    assert!(leak_check.hits.iter().all(|h| h.doc_id != "secret-plan"));

    // 7. kb-mcp JSON-RPC Server Bridge with outbound PII masking
    let mut ctx_l4 = ctx_l2.clone();
    if let Some(ref mut p) = ctx_l4.principal {
        p.clearance_level = DataClassification::Level4Secret;
    }
    let mcp = KbMcpServer::new(Arc::clone(&engine)).with_pii_masker(Arc::new(FnPiiMasker(
        |text: &str| text.replace("admin@secret.gov.vn", "[MASKED_EMAIL_1]"),
    )));
    let mcp_resp = mcp
        .handle_jsonrpc(
            &ctx_l4,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "search_knowledge",
                    "arguments": { "query": "khóa mật cấp 4", "top_k": 2 }
                }
            }),
        )
        .await;
    let payload = mcp_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(!payload.contains("admin@secret.gov.vn"));
    println!("[5. kb-mcp Bridge + PII Masker] Email masked cleanly before leaving workstation!");

    // 8. Right-to-Erasure across FTS5 + Vector + Graph
    let erased = engine.erase_subject("gov", "citizen-demo").await?;
    println!(
        "[6. Right-to-Erasure] Permanently erased {erased} records across SQLite FTS5, Vectors & Graph KB."
    );
    println!("\n=== Phase 2 Demo PASSED ===");
    Ok(())
}
