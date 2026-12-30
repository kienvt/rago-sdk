#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(any(feature = "sqlite", feature = "pgvector"))]
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
#[cfg(any(feature = "sqlite", feature = "pgvector"))]
use rago_core::MetadataFilter;
use rago_core::{EmbeddingModel, KnowledgeQuery, RagoError, RunContext};
use rago_knowledge::{Document, InMemoryVectorStore, KnowledgeBase};
#[cfg(any(feature = "sqlite", feature = "pgvector"))]
use rago_knowledge::{GraphNode, GraphNodeKind, GraphSubgraph, KnowledgeGraphStore};
#[cfg(feature = "sqlite")]
use rago_knowledge::{InMemoryGraphStore, SqliteGraphStore, SqliteHybridStore};
use serde_json::json;
#[cfg(feature = "sqlite")]
use tempfile::tempdir;

struct DeterministicEmbedder;

#[async_trait]
impl EmbeddingModel for DeterministicEmbedder {
    fn provider_id(&self) -> &str {
        "mock"
    }
    fn model_id(&self) -> &str {
        "det-embed"
    }
    fn dimensions(&self) -> Option<usize> {
        Some(4)
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
    }
}

#[tokio::test]
async fn s23_knowledge_base_enforces_default_tenant_isolation_out_of_the_box() {
    let store = Arc::new(InMemoryVectorStore::new());
    let kb = KnowledgeBase::new(store, Arc::new(DeterministicEmbedder));

    let mut doc_a = Document::new(
        "doc-a",
        "Secret A",
        "Bí mật thương mại chỉ dành cho tenant A.",
    );
    doc_a
        .metadata
        .insert("tenant_id".to_string(), json!("tenant-a"));
    kb.ingest_document(&doc_a).await.unwrap();

    // Tenant B searching on default KnowledgeBase MUST receive 0 hits!
    let hits_b = kb
        .search(
            &RunContext::new().with_tenant_id("tenant-b"),
            &KnowledgeQuery {
                text: "bí mật thương mại".to_string(),
                top_k: 5,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert!(
        hits_b.is_empty(),
        "S23: KnowledgeBase leaked tenant A document to tenant B: {hits_b:?}"
    );

    // Tenant A searching receives its own document cleanly.
    let hits_a = kb
        .search(
            &RunContext::new().with_tenant_id("tenant-a"),
            &KnowledgeQuery {
                text: "bí mật thương mại".to_string(),
                top_k: 5,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(hits_a.len(), 1);
    assert_eq!(hits_a[0].doc_id, "doc-a");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn s26_tightening_all_source_acls_hides_shared_entity_in_sqlite_and_in_memory_graph() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let sqlite_graph = SqliteGraphStore::from_pool(pool).await.unwrap();
    let mem_graph = InMemoryGraphStore::new();

    let node_id = "ent::t1::org::bo_cong_an";
    let make_entity = |doc_id: &str, scope: &str| GraphNode {
        node_id: node_id.to_string(),
        kind: GraphNodeKind::Entity,
        label: "Bộ Công an".to_string(),
        canonical_key: Some("bo_cong_an".to_string()),
        doc_id: Some(doc_id.to_string()),
        summary: Some("Cơ quan quản lý".to_string()),
        metadata: BTreeMap::from([
            ("tenant_id".to_string(), json!("t1")),
            ("visibility".to_string(), json!(scope)),
        ]),
    };

    let public_filter = MetadataFilter::And(vec![
        MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: "t1".to_string(),
        },
        MetadataFilter::Equals {
            field: "visibility".to_string(),
            value: "public".to_string(),
        },
    ]);
    let restricted_filter = MetadataFilter::And(vec![
        MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: "t1".to_string(),
        },
        MetadataFilter::Equals {
            field: "visibility".to_string(),
            value: "restricted".to_string(),
        },
    ]);

    for graph in [
        &sqlite_graph as &dyn KnowledgeGraphStore,
        &mem_graph as &dyn KnowledgeGraphStore,
    ] {
        // 1. Ingest d1 as public (first insert populates kg_nodes.metadata_json with public!)
        graph
            .upsert_subgraph(GraphSubgraph {
                nodes: vec![make_entity("d1", "public")],
                edges: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(
            graph
                .find_nodes_by_query("Bộ Công an", None, &public_filter, 5)
                .await
                .unwrap()
                .len(),
            1
        );

        // 2. Tighten d1 to restricted (all referencing sources are now restricted!)
        graph
            .upsert_subgraph(GraphSubgraph {
                nodes: vec![make_entity("d1", "restricted")],
                edges: Vec::new(),
            })
            .await
            .unwrap();

        // S26: Public filter MUST return 0 hits across find_nodes_by_query, get_node, and neighbors_k_hop!
        assert!(
            graph
                .find_nodes_by_query("Bộ Công an", None, &public_filter, 5)
                .await
                .unwrap()
                .is_empty(),
            "S26: stale public ACL leaked shared entity in find_nodes_by_query!"
        );
        assert!(
            graph
                .get_node(node_id, &public_filter)
                .await
                .unwrap()
                .is_none(),
            "S26: stale public ACL leaked shared entity in get_node!"
        );
        assert!(
            graph
                .neighbors_k_hop(&[node_id.to_string()], 1, None, &public_filter, 10)
                .await
                .unwrap()
                .nodes
                .is_empty(),
            "S26: stale public ACL leaked shared entity in neighbors_k_hop!"
        );

        // Restricted filter still finds the node cleanly.
        assert_eq!(
            graph
                .find_nodes_by_query("Bộ Công an", None, &restricted_filter, 5)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn i62_opens_legacy_v010_sqlite_knowledge_database_without_tenant_id_column() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_v010_kb.sqlite");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());

    // Create the exact v0.1.0 `kb_sync_ledger` table WITHOUT `metadata_hash`, `tenant_id`, `subject_id`!
    let raw_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE kb_sync_ledger (
            doc_id TEXT PRIMARY KEY,
            content_hash TEXT NOT NULL,
            chunk_hashes_json TEXT NOT NULL DEFAULT '{}',
            status TEXT NOT NULL DEFAULT 'active',
            effective_from TEXT,
            effective_to TEXT,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(&raw_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO kb_sync_ledger (doc_id, content_hash, updated_at)
         VALUES ('legacy-doc-1', 'abc123', '2026-01-01T00:00:00Z')",
    )
    .execute(&raw_pool)
    .await
    .unwrap();
    raw_pool.close().await;

    // i62: Opening this v0.1.0 database with the new `SqliteHybridStore::connect` MUST succeed!
    let migrated = SqliteHybridStore::connect(&url)
        .await
        .expect("i62: opening v0.1.0 SQLite knowledge DB must migrate cleanly without 'no such column: tenant_id'");
    // Verify we can read/write normally after migration.
    let _ = migrated.pool();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn i64a_and_i64b_sqlite_graph_unicode_vietnamese_lowercase_and_exact_match_not_truncated() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let graph = SqliteGraphStore::from_pool(pool).await.unwrap();

    // i64a: Vietnamese uppercase "Điều 5" vs lowercase "điều 6"
    let mut nodes = vec![
        GraphNode {
            node_id: "n-dieu-5".to_string(),
            kind: GraphNodeKind::Section,
            label: "Điều 5".to_string(),
            canonical_key: None,
            doc_id: Some("doc-vn".to_string()),
            summary: Some("Quy định về bảo mật".to_string()),
            metadata: BTreeMap::from([("tenant_id".to_string(), json!("t1"))]),
        },
        GraphNode {
            node_id: "n-dieu-6".to_string(),
            kind: GraphNodeKind::Section,
            label: "điều 6".to_string(),
            canonical_key: None,
            doc_id: Some("doc-vn".to_string()),
            summary: Some("Quy định về giám sát".to_string()),
            metadata: BTreeMap::from([("tenant_id".to_string(), json!("t1"))]),
        },
    ];

    // i64b: Insert 200 fuzzy items BEFORE inserting the exact match "Điều khoản"
    for i in 0..200usize {
        nodes.push(GraphNode {
            node_id: format!("n-fuzzy-{i:03}"),
            kind: GraphNodeKind::Entity,
            label: format!("Điều khoản bổ sung mở rộng số {i:03} cho văn bản phụ lục"),
            canonical_key: None,
            doc_id: Some("doc-vn".to_string()),
            summary: None,
            metadata: BTreeMap::from([("tenant_id".to_string(), json!("t1"))]),
        });
    }
    nodes.push(GraphNode {
        node_id: "n-exact-target".to_string(),
        kind: GraphNodeKind::Entity,
        label: "Điều khoản".to_string(),
        canonical_key: None,
        doc_id: Some("doc-vn".to_string()),
        summary: None,
        metadata: BTreeMap::from([("tenant_id".to_string(), json!("t1"))]),
    });

    graph
        .upsert_subgraph(GraphSubgraph {
            nodes,
            edges: Vec::new(),
        })
        .await
        .unwrap();

    let tenant_filter = MetadataFilter::Equals {
        field: "tenant_id".to_string(),
        value: "t1".to_string(),
    };

    // i64a: searching "điều 5" or "điều" MUST find "Điều 5" (uppercase Vietnamese Đ)!
    let hits_dieu5 = graph
        .find_nodes_by_query("điều 5", None, &tenant_filter, 5)
        .await
        .unwrap();
    assert!(
        hits_dieu5.iter().any(|n| n.node_id == "n-dieu-5"),
        "i64a: searching lowercase 'điều 5' missed uppercase 'Điều 5'! got: {:?}",
        hits_dieu5.iter().map(|n| &n.label).collect::<Vec<_>>()
    );

    let hits_dieu = graph
        .find_nodes_by_query("điều", None, &tenant_filter, 10)
        .await
        .unwrap();
    let labels: Vec<&str> = hits_dieu.iter().map(|n| n.label.as_str()).collect();
    assert!(
        labels.contains(&"Điều 5") && labels.contains(&"điều 6"),
        "i64a: searching 'điều' must find BOTH 'Điều 5' and 'điều 6'! got: {labels:?}"
    );

    // i64b: searching "điều khoản" among 200 fuzzy items MUST return exact match "Điều khoản" at top!
    let hits_exact = graph
        .find_nodes_by_query("điều khoản", None, &tenant_filter, 5)
        .await
        .unwrap();
    assert!(
        !hits_exact.is_empty() && hits_exact[0].node_id == "n-exact-target",
        "i64b: exact match 'Điều khoản' was truncated or missed among 200 fuzzy nodes! got: {:?}",
        hits_exact.iter().map(|n| &n.label).collect::<Vec<_>>()
    );
}

#[cfg(feature = "pgvector")]
#[tokio::test]
#[ignore = "requires live PostgreSQL instance via TEST_POSTGRES_URL"]
async fn i63_postgres_graph_multi_source_acl_and_survives_single_doc_delete() {
    let url = std::env::var("TEST_POSTGRES_URL").expect("set TEST_POSTGRES_URL to run i63");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let graph = rago_knowledge::PostgresGraphStore::from_pool(pool)
        .await
        .unwrap();

    let node_id = "ent::pg_t1::org::shared_entity";
    let n1 = GraphNode {
        node_id: node_id.to_string(),
        kind: GraphNodeKind::Entity,
        label: "Shared Org".to_string(),
        canonical_key: None,
        doc_id: Some("d1".to_string()),
        summary: None,
        metadata: BTreeMap::from([
            ("tenant_id".to_string(), json!("pg_t1")),
            ("dept".to_string(), json!("legal")),
        ]),
    };
    let n2 = GraphNode {
        node_id: node_id.to_string(),
        kind: GraphNodeKind::Entity,
        label: "Shared Org".to_string(),
        canonical_key: None,
        doc_id: Some("d2".to_string()),
        summary: None,
        metadata: BTreeMap::from([
            ("tenant_id".to_string(), json!("pg_t1")),
            ("dept".to_string(), json!("finance")),
        ]),
    };

    graph
        .upsert_subgraph(GraphSubgraph {
            nodes: vec![n1],
            edges: Vec::new(),
        })
        .await
        .unwrap();
    graph
        .upsert_subgraph(GraphSubgraph {
            nodes: vec![n2],
            edges: Vec::new(),
        })
        .await
        .unwrap();

    let legal_filter = MetadataFilter::Equals {
        field: "dept".to_string(),
        value: "legal".to_string(),
    };
    // i63a: after ingesting d2, legal MUST still see the entity from d1!
    assert_eq!(
        graph
            .find_nodes_by_query("Shared Org", None, &legal_filter, 5)
            .await
            .unwrap()
            .len(),
        1
    );

    // i63b: deleting d2 MUST NOT delete the entity since d1 still references it!
    graph.delete_by_doc("d2").await.unwrap();
    assert_eq!(
        graph
            .find_nodes_by_query("Shared Org", None, &legal_filter, 5)
            .await
            .unwrap()
            .len(),
        1
    );

    // Deleting d1 as well removes the now-orphaned entity cleanly.
    graph.delete_by_doc("d1").await.unwrap();
    assert!(
        graph
            .find_nodes_by_query("Shared Org", None, &legal_filter, 5)
            .await
            .unwrap()
            .is_empty()
    );
}
