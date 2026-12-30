#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use rago_core::{MetadataFilter, MockModel};
use rago_knowledge::{
    Document, DocumentOutline, GraphExtractor, GraphNode, GraphNodeKind, GraphSubgraph,
    InMemoryGraphStore, KnowledgeGraphStore, LlmEntityRelationExtractor, OntologySpec,
    StructuralChunker,
};
use serde_json::json;

#[tokio::test]
async fn s27a_llm_graph_extractor_scopes_entity_ids_by_tenant() {
    let model = Arc::new(MockModel::new("mock", "llm"));
    let payload = r#"{"triples":[{"subject":"Công ty X","subject_type":"org","relation":"RELATES_TO","object":"Dự án Alpha","object_type":"project","evidence":"x"}]}"#;
    model.push_text(payload);
    model.push_text(payload);

    let extractor = LlmEntityRelationExtractor::new(model, OntologySpec::default());
    let chunker = StructuralChunker::default();

    let mut doc_a = Document::new("doc-a", "A", "Công ty X làm Dự án Alpha");
    doc_a
        .metadata
        .insert("tenant_id".to_string(), json!("tenant-a"));
    doc_a
        .metadata
        .insert("secret_note".to_string(), json!("TENANT_A_TOP_SECRET"));

    let mut doc_b = Document::new("doc-b", "B", "Công ty X làm Dự án Alpha");
    doc_b
        .metadata
        .insert("tenant_id".to_string(), json!("tenant-b"));
    doc_b
        .metadata
        .insert("secret_note".to_string(), json!("TENANT_B_NOTE"));

    let chunks_a = chunker.chunk(&doc_a);
    let chunks_b = chunker.chunk(&doc_b);

    let outline_a = DocumentOutline {
        doc_id: doc_a.id.clone(),
        doc_title: doc_a.title.clone(),
        canonical_code: None,
        roots: Vec::new(),
    };
    let outline_b = DocumentOutline {
        doc_id: doc_b.id.clone(),
        doc_title: doc_b.title.clone(),
        canonical_code: None,
        roots: Vec::new(),
    };
    let sub_a = extractor
        .extract(&doc_a, &outline_a, &chunks_a)
        .await
        .unwrap();
    let sub_b = extractor
        .extract(&doc_b, &outline_b, &chunks_b)
        .await
        .unwrap();

    let graph = InMemoryGraphStore::new();
    graph.upsert_subgraph(sub_a.clone()).await.unwrap();
    graph.upsert_subgraph(sub_b.clone()).await.unwrap();

    let filter_b = MetadataFilter::Equals {
        field: "tenant_id".to_string(),
        value: "tenant-b".to_string(),
    };
    let nodes_b = graph
        .find_nodes_by_query("Công ty X", None, &filter_b, 5)
        .await
        .unwrap();
    assert_eq!(nodes_b.len(), 1);
    assert!(
        nodes_b[0].node_id.contains("tenant-b"),
        "S27a: LLM entity ID must include tenant_id: {}",
        nodes_b[0].node_id
    );
    assert_eq!(
        nodes_b[0]
            .metadata
            .get("secret_note")
            .and_then(|v| v.as_str()),
        Some("TENANT_B_NOTE"),
        "S27a: tenant B must NEVER see tenant A's secret_note metadata!"
    );

    #[cfg(feature = "sqlite")]
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let sqlite_graph = rago_knowledge::SqliteGraphStore::from_pool(pool)
            .await
            .unwrap();
        sqlite_graph.upsert_subgraph(sub_a).await.unwrap();
        sqlite_graph.upsert_subgraph(sub_b).await.unwrap();
        let s_nodes_b = sqlite_graph
            .find_nodes_by_query("Công ty X", None, &filter_b, 5)
            .await
            .unwrap();
        assert_eq!(s_nodes_b.len(), 1);
        assert_eq!(
            s_nodes_b[0]
                .metadata
                .get("secret_note")
                .and_then(|v| v.as_str()),
            Some("TENANT_B_NOTE")
        );
    }
}

#[tokio::test]
async fn s27b_shared_entity_projects_only_caller_authorized_source_doc_and_metadata() {
    let mem_graph = InMemoryGraphStore::new();

    let shared_id = "ent::t1::org::shared_partner";
    let node_legal = GraphNode {
        node_id: shared_id.to_string(),
        kind: GraphNodeKind::Entity,
        label: "Đối tác Shared".to_string(),
        canonical_key: Some("doi_tac_shared".to_string()),
        doc_id: Some("doc-legal-1".to_string()),
        summary: None,
        metadata: BTreeMap::from([
            ("tenant_id".to_string(), json!("t1")),
            ("dept".to_string(), json!("legal")),
            (
                "internal_note".to_string(),
                json!("LEGAL_CONFIDENTIAL_MEMO"),
            ),
        ]),
    };
    let node_it = GraphNode {
        node_id: shared_id.to_string(),
        kind: GraphNodeKind::Entity,
        label: "Đối tác Shared".to_string(),
        canonical_key: Some("doi_tac_shared".to_string()),
        doc_id: Some("doc-it-2".to_string()),
        summary: None,
        metadata: BTreeMap::from([
            ("tenant_id".to_string(), json!("t1")),
            ("dept".to_string(), json!("it")),
            ("internal_note".to_string(), json!("IT_PUBLIC_NOTE")),
        ]),
    };

    let it_filter = MetadataFilter::And(vec![
        MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: "t1".to_string(),
        },
        MetadataFilter::Equals {
            field: "dept".to_string(),
            value: "it".to_string(),
        },
    ]);

    let verify = |graph: Arc<dyn KnowledgeGraphStore>| {
        let nl = node_legal.clone();
        let ni = node_it.clone();
        let flt = it_filter.clone();
        async move {
            graph
                .upsert_subgraph(GraphSubgraph {
                    nodes: vec![nl],
                    edges: Vec::new(),
                })
                .await
                .unwrap();
            graph
                .upsert_subgraph(GraphSubgraph {
                    nodes: vec![ni],
                    edges: Vec::new(),
                })
                .await
                .unwrap();

            let hits = graph
                .find_nodes_by_query("Đối tác Shared", None, &flt, 5)
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(
                hits[0].doc_id.as_deref(),
                Some("doc-it-2"),
                "S27b: IT query must receive IT's doc_id, not legal's!"
            );
            assert_eq!(
                hits[0]
                    .metadata
                    .get("internal_note")
                    .and_then(|v| v.as_str()),
                Some("IT_PUBLIC_NOTE"),
                "S27b: IT query leaked legal's metadata: {:?}",
                hits[0].metadata
            );

            let fetched = graph.get_node(shared_id, &flt).await.unwrap().unwrap();
            assert_eq!(fetched.doc_id.as_deref(), Some("doc-it-2"));
            assert_eq!(
                fetched
                    .metadata
                    .get("internal_note")
                    .and_then(|v| v.as_str()),
                Some("IT_PUBLIC_NOTE")
            );

            let sub = graph
                .neighbors_k_hop(&[shared_id.to_string()], 1, None, &flt, 10)
                .await
                .unwrap();
            assert_eq!(sub.nodes.len(), 1);
            assert_eq!(sub.nodes[0].doc_id.as_deref(), Some("doc-it-2"));
            assert_eq!(
                sub.nodes[0]
                    .metadata
                    .get("internal_note")
                    .and_then(|v| v.as_str()),
                Some("IT_PUBLIC_NOTE")
            );
        }
    };

    verify(Arc::new(mem_graph)).await;

    #[cfg(feature = "sqlite")]
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let sqlite_graph = rago_knowledge::SqliteGraphStore::from_pool(pool)
            .await
            .unwrap();
        verify(Arc::new(sqlite_graph)).await;
    }
}
