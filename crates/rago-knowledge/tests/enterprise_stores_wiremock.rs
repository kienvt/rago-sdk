#![cfg(all(feature = "opensearch", feature = "milvus", feature = "neo4j"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use rago_core::{MetadataFilter, RunContext};
use rago_knowledge::{
    DocumentChunk, GraphEdge, GraphNode, GraphNodeKind, GraphQueryMode, GraphQueryRequest,
    GraphRelation, GraphSubgraph, KnowledgeEngine, KnowledgeGraphStore, LexicalIndex, MilvusStore,
    Neo4jGraphStore, OpenSearchStore, VectorRecord, VectorStore, compile_milvus_filter,
    compile_neo4j_filter, compile_opensearch_filter,
};
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_acl_filter() -> MetadataFilter {
    MetadataFilter::And(vec![
        MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: "ministry".to_string(),
        },
        MetadataFilter::In {
            field: "department".to_string(),
            values: vec!["legal".to_string(), "it".to_string()],
        },
        MetadataFilter::LteInt {
            field: "clearance_level".to_string(),
            value: 2,
        },
    ])
}

#[test]
fn enterprise_filter_compilers_translate_acl_and_reject_field_injection() {
    let filter = sample_acl_filter();

    // 1. OpenSearch DSL
    let os_dsl = compile_opensearch_filter(&filter).unwrap();
    let os_str = os_dsl.to_string();
    assert!(os_str.contains("metadata.tenant_id"));
    assert!(os_str.contains("metadata.department"));
    assert!(os_str.contains("metadata.clearance_level"));
    assert!(os_str.contains("\"lte\":2"));

    // 2. Milvus Expression
    let milvus_expr = compile_milvus_filter(&filter).unwrap();
    assert!(milvus_expr.contains("metadata[\"tenant_id\"] == \"ministry\""));
    assert!(milvus_expr.contains("metadata[\"clearance_level\"] <= 2"));
    assert!(milvus_expr.contains("json_contains_any(metadata[\"department\"]"));

    // 3. Neo4j Parameterized Cypher
    let mut params = BTreeMap::new();
    let mut idx = 1usize;
    let cypher = compile_neo4j_filter(&filter, "n", &mut params, &mut idx).unwrap();
    assert!(cypher.contains("n.`meta_tenant_id`"));
    assert!(cypher.contains("n.`meta_clearance_level`"));
    assert_eq!(params.len(), 3);

    // Injection attempts in metadata field names MUST be rejected by all 3 compilers!
    let malicious = MetadataFilter::Equals {
        field: "tenant_id`}) DETACH DELETE (n)//".to_string(),
        value: "x".to_string(),
    };
    assert!(compile_opensearch_filter(&malicious).is_err());
    assert!(compile_milvus_filter(&malicious).is_err());
    assert!(compile_neo4j_filter(&malicious, "n", &mut BTreeMap::new(), &mut 1).is_err());
}

#[tokio::test]
async fn opensearch_store_prefiltered_bm25_knn_lookup_erasure_and_error_scrubbing() {
    let server = MockServer::start().await;

    // 1. Bulk upsert
    Mock::given(method("POST"))
        .and(path("/_bulk"))
        .and(header("authorization", "Bearer os-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "errors": false })))
        .mount(&server)
        .await;

    // 2. BM25 lexical search MUST include `bool.filter` with `metadata.clearance_level`
    Mock::given(method("POST"))
        .and(path("/rago_kb/_search"))
        .and(body_string_contains("\"match\""))
        .and(body_string_contains("metadata.clearance_level"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": {
                "hits": [
                    {
                        "_id": "doc-1#c0",
                        "_score": 4.2,
                        "_source": {
                            "chunk_id": "doc-1#c0",
                            "doc_id": "doc-1",
                            "text": "Điều 18 Luật 134/2025/QH15 báo cáo 72 giờ",
                            "metadata": {
                                "tenant_id": "ministry",
                                "department": "legal",
                                "clearance_level": 2
                            }
                        }
                    },
                    {
                        "_id": "doc-secret#c0",
                        "_score": 9.9,
                        "_source": {
                            "chunk_id": "doc-secret#c0",
                            "doc_id": "doc-secret",
                            "text": "Secret leak defense check",
                            "metadata": {
                                "tenant_id": "ministry",
                                "department": "legal",
                                "clearance_level": 4
                            }
                        }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    // 3. k-NN vector search MUST include `knn.embedding.filter`
    Mock::given(method("POST"))
        .and(path("/rago_kb/_search"))
        .and(body_string_contains("\"knn\""))
        .and(body_string_contains("metadata.tenant_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "hits": {
                "hits": [
                    {
                        "_id": "doc-1#c0",
                        "_score": 0.91,
                        "_source": {
                            "chunk_id": "doc-1#c0",
                            "doc_id": "doc-1",
                            "text": "Điều 18 Luật 134/2025/QH15",
                            "metadata": {
                                "tenant_id": "ministry",
                                "department": "it",
                                "clearance_level": 1
                            }
                        }
                    }
                ]
            }
        })))
        .mount(&server)
        .await;

    // 4. Right-to-Erasure `_delete_by_query`
    Mock::given(method("POST"))
        .and(path("/rago_kb/_delete_by_query"))
        .and(body_string_contains("metadata.subject_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "deleted": 3 })))
        .mount(&server)
        .await;

    let store = OpenSearchStore::new(server.uri(), "rago_kb")
        .unwrap()
        .with_api_key("os-token");

    let chunk = DocumentChunk {
        chunk_id: "doc-1#c0".to_string(),
        doc_id: "doc-1".to_string(),
        chunk_index: 0,
        section: Some("Điều 18".to_string()),
        text: "Điều 18 Luật 134/2025/QH15".to_string(),
        metadata: BTreeMap::from([("tenant_id".to_string(), json!("ministry"))]),
        parent_id: None,
        toc_node_id: None,
        heading_path: None,
        page_range: None,
        byte_range: (0, 26),
        content_hash: "abc".to_string(),
        chunk_kind: Default::default(),
        is_parent: false,
    };
    store.upsert_chunks(vec![chunk]).await.unwrap();

    let filter = sample_acl_filter();
    let lex_hits = store
        .search_lexical("báo cáo 72 giờ", 5, &filter)
        .await
        .unwrap();
    // Defense-in-depth MUST also reject the Level-4 row even if mock returned it!
    assert_eq!(lex_hits.len(), 1);
    assert_eq!(lex_hits[0].doc_id, "doc-1");

    let vec_hits = store.search(&[0.1, 0.2, 0.3], 5, &filter).await.unwrap();
    assert_eq!(vec_hits.len(), 1);
    assert_eq!(vec_hits[0].id, "doc-1#c0");

    let erased = VectorStore::delete_by_subject(&store, "ministry", "citizen-99")
        .await
        .unwrap();
    assert_eq!(erased, 3);

    // Verify error scrubbing on HTTP 500
    let fail_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rago_kb/_search"))
        .respond_with(ResponseTemplate::new(500).set_body_string("RAW_OPENSEARCH_STACKTRACE"))
        .mount(&fail_srv)
        .await;
    let fail_store = OpenSearchStore::new(fail_srv.uri(), "rago_kb").unwrap();
    let err = fail_store
        .search(&[0.1, 0.2], 2, &filter)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("RAW_OPENSEARCH_STACKTRACE"));
}

#[tokio::test]
async fn milvus_store_v2_rest_prefiltered_search_upsert_and_erasure() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v2/vectordb/entities/upsert"))
        .and(header("authorization", "Bearer root:Milvus"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "code": 0, "data": { "upsertCount": 1 } })),
        )
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v2/vectordb/entities/search"))
        .and(body_string_contains("\"filter\""))
        .and(body_string_contains("clearance_level"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": 0,
            "data": [
                {
                    "id": "law-134#c1",
                    "doc_id": "law-134",
                    "text": "Điều 18 báo cáo sự cố 72 giờ",
                    "distance": 0.94,
                    "metadata": {
                        "tenant_id": "ministry",
                        "department": "legal",
                        "clearance_level": 2
                    }
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v2/vectordb/entities/delete"))
        .and(body_string_contains("subject_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": 0,
            "data": { "deleteCount": 4 }
        })))
        .mount(&server)
        .await;

    let store = MilvusStore::new(server.uri(), "rago_chunks")
        .unwrap()
        .with_db_name("gov_db")
        .with_token("root:Milvus");

    store
        .upsert(vec![VectorRecord {
            id: "law-134#c1".to_string(),
            doc_id: "law-134".to_string(),
            text: "Điều 18 báo cáo sự cố 72 giờ".to_string(),
            embedding: vec![0.5, 0.5],
            metadata: BTreeMap::from([("tenant_id".to_string(), json!("ministry"))]),
        }])
        .await
        .unwrap();

    let hits = store
        .search(&[0.5, 0.5], 5, &sample_acl_filter())
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "law-134");
    assert!((hits[0].score - 0.94).abs() < 1e-4);

    let erased = store
        .delete_by_subject("ministry", "citizen-42")
        .await
        .unwrap();
    assert_eq!(erased, 4);
}

#[tokio::test]
async fn neo4j_graph_store_enforces_per_hop_cypher_acl_stub_resolution_and_engine_integration() {
    let server = MockServer::start().await;

    // 1. Stub resolution / node & edge upsert Cypher requests
    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains("MERGE (n:RagoNode"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "fields": [], "values": [] }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains("DETACH DELETE stub"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "fields": [], "values": [] }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains("MERGE (a)-[r:RAGO_REL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "fields": [], "values": [] }
        })))
        .mount(&server)
        .await;

    // 2. get_node lookup
    let meta_l2_json = json!({
        "tenant_id": "ministry",
        "department": "legal",
        "clearance_level": 2
    })
    .to_string();

    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains(
            "MATCH (n:RagoNode {node_id: $node_id})",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "fields": ["node"],
                "values": [[{
                    "node_id": "doc::law-134",
                    "kind": "document",
                    "label": "Luật Trí tuệ nhân tạo 134/2025/QH15",
                    "canonical_key": "doc:134/2025/qh15",
                    "doc_id": "law-134",
                    "metadata_json": meta_l2_json
                }]]
            }
        })))
        .mount(&server)
        .await;

    // 3. ACL-aware K-hop query MUST send `ALL(n IN nodes(p) WHERE` & `ALL(r IN relationships(p) WHERE`
    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains("ALL(n IN nodes(p) WHERE"))
        .and(body_string_contains("ALL(r IN relationships(p) WHERE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "fields": ["nodes", "edges"],
                "values": [[
                    [
                        {
                            "node_id": "doc::law-134",
                            "kind": "document",
                            "label": "Luật Trí tuệ nhân tạo 134/2025/QH15",
                            "doc_id": "law-134",
                            "metadata_json": meta_l2_json
                        },
                        {
                            "node_id": "doc::tt-05",
                            "kind": "document",
                            "label": "Thông tư 05/2026/TT-BCA",
                            "doc_id": "tt-05",
                            "metadata_json": meta_l2_json
                        }
                    ],
                    [
                        {
                            "edge_id": "e_amend",
                            "from_id": "doc::tt-05",
                            "to_id": "doc::law-134",
                            "relation": "AMENDS",
                            "weight": 1.0,
                            "doc_id": "tt-05",
                            "evidence_snippet": "Sửa đổi Điều 18 Luật 134/2025/QH15",
                            "metadata_json": meta_l2_json
                        }
                    ]
                ]]
            }
        })))
        .mount(&server)
        .await;

    // 4. Right-to-Erasure DETACH DELETE
    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .and(body_string_contains("DETACH DELETE x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "fields": ["deleted"], "values": [[2]] }
        })))
        .mount(&server)
        .await;

    let neo4j = Arc::new(
        Neo4jGraphStore::new(server.uri(), "neo4j")
            .unwrap()
            .with_basic_auth("neo4j", "secret"),
    );

    // Upsert real node + edge
    let meta_l2 = BTreeMap::from([
        ("tenant_id".to_string(), json!("ministry")),
        ("department".to_string(), json!("legal")),
        ("clearance_level".to_string(), json!(2)),
    ]);
    neo4j
        .upsert_subgraph(GraphSubgraph {
            nodes: vec![GraphNode {
                node_id: "doc::law-134".to_string(),
                kind: GraphNodeKind::Document,
                label: "Luật Trí tuệ nhân tạo 134/2025/QH15".to_string(),
                canonical_key: Some("doc:134/2025/qh15".to_string()),
                doc_id: Some("law-134".to_string()),
                summary: None,
                metadata: meta_l2.clone(),
            }],
            edges: vec![GraphEdge {
                edge_id: "e_amend".to_string(),
                from_id: "doc::tt-05".to_string(),
                to_id: "doc::law-134".to_string(),
                relation: GraphRelation::Amends,
                weight: 1.0,
                doc_id: Some("tt-05".to_string()),
                evidence_chunk_id: None,
                evidence_snippet: Some("Sửa đổi Điều 18".to_string()),
                metadata: meta_l2,
            }],
        })
        .await
        .unwrap();

    // Plug Neo4jGraphStore directly into KnowledgeEngine (explicit NoOpRagFilter for wiremock Cypher matcher).
    let engine = KnowledgeEngine::builder()
        .with_graph_store(neo4j.clone())
        .with_filter_hook(Arc::new(rago_core::NoOpRagFilter))
        .build();
    let impact = engine
        .query_graph(
            &RunContext::new(),
            &GraphQueryRequest {
                mode: GraphQueryMode::Impact,
                query: "law-134".to_string(),
                target: None,
                max_hops: 2,
                limit: 20,
            },
        )
        .await
        .unwrap();
    assert_eq!(impact.subgraph.nodes.len(), 2);
    assert_eq!(impact.subgraph.edges[0].relation, GraphRelation::Amends);

    let erased = neo4j.delete_by_subject("ministry", "subj-1").await.unwrap();
    assert_eq!(erased, 2);

    // Ensure Neo4j errors never leak internal stack traces
    let err_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/db/neo4j/query/v2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "code": "Neo.ClientError.Security.Unauthorized", "message": "SECRET_INTERNAL_DETAIL" }]
        })))
        .mount(&err_srv)
        .await;
    let err_neo = Neo4jGraphStore::new(err_srv.uri(), "neo4j").unwrap();
    let err = err_neo
        .get_node("doc::x", &MetadataFilter::None)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Neo.ClientError.Security.Unauthorized")
    );
    assert!(!err.to_string().contains("SECRET_INTERNAL_DETAIL"));
    let _unused: Value = json!({});
}
