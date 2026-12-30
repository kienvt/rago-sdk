#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_core::{KnowledgeQuery, RunContext};
use rago_knowledge::{
    Document, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder, StructuralChunker,
};

#[tokio::test]
async fn i115_knowledge_base_reingest_deletes_stale_trailing_chunks() {
    let store = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::new(64));
    let kb =
        KnowledgeBase::new(store.clone(), embedder).with_chunker(StructuralChunker::new(120, 0));

    // 1. Ingest a long multi-chunk document containing an old keyword in a later chunk.
    let v1 = Document::new(
        "policy-115",
        "Policy V1",
        format!(
            "{}\n\n{}\n\n{}",
            "Section 1: Quy định chung về bảo mật thông tin nội bộ doanh nghiệp.".repeat(3),
            "Section 2: Thủ tục phê duyệt tài liệu nội bộ theo quy trình chuẩn.".repeat(3),
            "Section 3: OBSOLETE_CLAUSE_99999 đã bị bãi bỏ hoàn toàn.".repeat(3),
        ),
    );
    let count_v1 = kb.ingest_document(&v1).await.unwrap();
    assert!(count_v1 >= 3, "expected >= 3 chunks for v1, got {count_v1}");

    // 2. Re-ingest a MUCH shorter updated version of the same `doc_id`!
    let v2 = Document::new(
        "policy-115",
        "Policy V2",
        "Section 1: Phiên bản rút gọn mới nhất chỉ gồm 1 đoạn duy nhất.",
    );
    let count_v2 = kb.ingest_document(&v2).await.unwrap();
    assert_eq!(count_v2, 1);

    // 3. Searching for the obsolete clause MUST NOT return any stale v1 chunk!
    let hits = kb
        .search(
            &RunContext::new(),
            &KnowledgeQuery {
                text: "OBSOLETE_CLAUSE_99999".to_string(),
                top_k: 10,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert!(
        !hits
            .iter()
            .any(|h| h.text.contains("OBSOLETE_CLAUSE_99999")),
        "i115: stale chunk from previous document version survived re-ingest! hits={hits:?}"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn i72_sqlite_graph_ensure_schema_backfills_unicode_lowercase_columns_on_legacy_rows() {
    use rago_core::MetadataFilter;
    use rago_knowledge::{KnowledgeGraphStore, SqliteGraphStore};

    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    // Simulate a legacy pre-v0.3.0 `kg_nodes` schema WITHOUT `label_lower` or `search_text`!
    sqlx::query(
        "CREATE TABLE kg_nodes (
            node_id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            label TEXT NOT NULL,
            canonical_key TEXT,
            doc_id TEXT,
            summary TEXT,
            tenant_id TEXT,
            subject_id TEXT,
            metadata_json TEXT NOT NULL DEFAULT '{}'
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO kg_nodes (node_id, kind, label, canonical_key, doc_id, summary, tenant_id, metadata_json)
         VALUES ('n-legacy-1', 'section', 'Điều 18 - Bảo vệ Dữ liệu', '134/2025/QH15', 'doc-legacy', 'Quy định về xử lý ĐẶC BIỆT', 't1', '{\"tenant_id\":\"t1\"}')",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Upgrading via SqliteGraphStore::from_pool MUST backfill `label_lower`, `search_text`, and `kg_node_sources`!
    let store = SqliteGraphStore::from_pool(pool).await.unwrap();
    let filter = MetadataFilter::Equals {
        field: "tenant_id".to_string(),
        value: "t1".to_string(),
    };
    let found = store
        .find_nodes_by_query("điều 18 đặc biệt", None, &filter, 5)
        .await
        .unwrap();
    assert_eq!(
        found.len(),
        1,
        "i72: upgraded legacy Vietnamese row must be searchable case-insensitively after ensure_schema backfill!"
    );
    assert_eq!(found[0].node_id, "n-legacy-1");
}

#[cfg(feature = "pgvector")]
#[test]
fn pgvector_hnsw_index_uses_halfvec_above_2000_dims() {
    use rago_knowledge::build_pgvector_hnsw_index_sql;

    let sql_1536 = build_pgvector_hnsw_index_sql("kb_chunks", 1536);
    assert!(sql_1536.contains("embedding vector_cosine_ops"));

    let sql_3072 = build_pgvector_hnsw_index_sql("kb_chunks", 3072);
    assert!(sql_3072.contains("embedding::halfvec(3072)"));
    assert!(sql_3072.contains("halfvec_cosine_ops"));
}
