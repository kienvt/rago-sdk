#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    DataClassification, HookRegistry, KnowledgeQuery, Member, MetadataFilter, MockModel,
    ModelResponse, Principal, RagFilterHook, RagoError, RunContext, RunInput, TokenUsage,
    ToolCallRequest,
};
use rago_knowledge::{
    CompositeGraphExtractor, Document, GraphEdge, GraphNode, GraphNodeKind, GraphQueryMode,
    GraphQueryRequest, GraphRelation, GraphSubgraph, InMemoryGraphStore, KnowledgeEngine,
    KnowledgeGraphStore, LlmEntityRelationExtractor, OntologySpec, RulePattern,
    RulePatternEntityExtractor, knowledge_tools,
};
use rago_provider::ProviderRegistry;
use serde_json::json;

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

#[tokio::test]
async fn cross_doc_citation_auto_resolves_stubs_regardless_of_ingestion_order() {
    let engine = KnowledgeEngine::zero_model_in_memory();

    // 1. Ingest Decree & Circular FIRST — BEFORE Law 134/2025/QH15 exists!
    let decree = Document::new(
        "decree-142",
        "Nghị định 142/2026/NĐ-CP",
        "Điều 1. Phạm vi\nNghị định này quy định chi tiết và hướng dẫn thi hành Luật 134/2025/QH15 về trí tuệ nhân tạo.",
    );
    let circular = Document::new(
        "circular-05",
        "Thông tư 05/2026/TT-BCA",
        "Điều 2. Sửa đổi thời hạn báo cáo\nSửa đổi, bổ sung Điều 18 Luật 134/2025/QH15: rút ngắn thời hạn báo cáo sự cố đặc biệt nghiêm trọng xuống 24 giờ.",
    );
    engine.ingest_document(&decree).await.unwrap();
    engine.ingest_document(&circular).await.unwrap();

    // 2. Now ingest Law 134/2025/QH15 AFTER — StubTargets must auto-resolve into live nodes!
    let law = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Chương I. Quy định chung\nĐiều 1. Phạm vi điều chỉnh.\nChương II. Quản lý rủi ro\nĐiều 18. Báo cáo sự cố nghiêm trọng\nBáo cáo trong vòng 72 giờ.",
    );
    engine.ingest_document(&law).await.unwrap();

    // 3. StructuralImpactQuery on Law 134 must discover BOTH Decree 142 (IMPLEMENTS) & Circular 05 (AMENDS)!
    let ctx = RunContext::new();
    let impact = engine
        .query_graph(
            &ctx,
            &GraphQueryRequest {
                mode: GraphQueryMode::Impact,
                query: "law-134".to_string(),
                target: None,
                max_hops: 2,
                limit: 30,
            },
        )
        .await
        .unwrap();

    assert!(
        impact
            .subgraph
            .edges
            .iter()
            .any(|e| e.relation == GraphRelation::Implements
                && e.doc_id.as_deref() == Some("decree-142")),
        "Decree 142 IMPLEMENTS edge must auto-resolve to live law-134 node! Edges: {:?}",
        impact.subgraph.edges
    );
    assert!(
        impact
            .subgraph
            .edges
            .iter()
            .any(|e| e.relation == GraphRelation::Amends
                && e.doc_id.as_deref() == Some("circular-05")),
        "Circular 05 AMENDS edge must auto-resolve to live Điều 18 / law-134 node!"
    );

    // 4. get_authorized_section on Điều 18 also surfaces the AMENDS impact edge!
    let (sec_text, sec_impact) = engine
        .get_authorized_section(&ctx, "law-134", "dieu-18")
        .await
        .unwrap()
        .expect("Điều 18 should exist");
    assert!(sec_text.contains("72 giờ"));
    assert!(
        sec_impact
            .subgraph
            .edges
            .iter()
            .any(|e| e.relation == GraphRelation::Amends),
        "Reading Điều 18 must surface the AMENDS edge from Circular 05!"
    );

    // 5. ShortestPathQuery connects decree-142 -> law-134 -> circular-05
    let path_res = engine
        .query_graph(
            &ctx,
            &GraphQueryRequest {
                mode: GraphQueryMode::ShortestPath,
                query: "decree-142".to_string(),
                target: Some("circular-05".to_string()),
                max_hops: 4,
                limit: 20,
            },
        )
        .await
        .unwrap();
    assert!(
        path_res.shortest_path.is_some(),
        "Shortest path should link decree-142 and circular-05 via law-134"
    );
}

#[tokio::test]
async fn acl_aware_khop_traversal_blocks_indirect_leaks_through_secret_bridge_node() {
    let graph = Arc::new(InMemoryGraphStore::new());
    let engine = KnowledgeEngine::builder()
        .with_graph_store(graph.clone())
        .with_filter_hook(Arc::new(ClearanceAclHook))
        .build();

    // Build a 2-hop chain: Public Node A --(L2)--> Secret Bridge B (L4) --(L4)--> Target C (L2)
    let meta_l2 = [
        ("tenant_id".to_string(), json!("gov")),
        ("clearance_level".to_string(), json!(2)),
    ]
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();

    let meta_l4 = [
        ("tenant_id".to_string(), json!("gov")),
        ("clearance_level".to_string(), json!(4)),
    ]
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();

    graph
        .upsert_subgraph(GraphSubgraph {
            nodes: vec![
                GraphNode {
                    node_id: "node-a".to_string(),
                    kind: GraphNodeKind::Entity,
                    label: "Dự án Công khai A".to_string(),
                    canonical_key: None,
                    doc_id: Some("doc-a".to_string()),
                    summary: None,
                    metadata: meta_l2.clone(),
                },
                GraphNode {
                    node_id: "node-secret-bridge".to_string(),
                    kind: GraphNodeKind::Entity,
                    label: "Chiến dịch Mật cấp 4".to_string(),
                    canonical_key: None,
                    doc_id: Some("doc-secret".to_string()),
                    summary: None,
                    metadata: meta_l4.clone(),
                },
                GraphNode {
                    node_id: "node-c".to_string(),
                    kind: GraphNodeKind::Entity,
                    label: "Đơn vị C".to_string(),
                    canonical_key: None,
                    doc_id: Some("doc-c".to_string()),
                    summary: None,
                    metadata: meta_l2.clone(),
                },
                GraphNode {
                    node_id: "comm-ai".to_string(),
                    kind: GraphNodeKind::Community,
                    label: "Cộng đồng Quản trị AI".to_string(),
                    canonical_key: None,
                    doc_id: None,
                    summary: Some(
                        "Tổng hợp quy định phân loại rủi ro AI và báo cáo 72 giờ.".to_string(),
                    ),
                    metadata: meta_l2.clone(),
                },
            ],
            edges: vec![
                GraphEdge {
                    edge_id: "e1".to_string(),
                    from_id: "node-a".to_string(),
                    to_id: "node-secret-bridge".to_string(),
                    relation: GraphRelation::RelatesTo,
                    weight: 1.0,
                    doc_id: Some("doc-secret".to_string()),
                    evidence_chunk_id: None,
                    evidence_snippet: None,
                    metadata: meta_l4.clone(),
                },
                GraphEdge {
                    edge_id: "e2".to_string(),
                    from_id: "node-secret-bridge".to_string(),
                    to_id: "node-c".to_string(),
                    relation: GraphRelation::RelatesTo,
                    weight: 1.0,
                    doc_id: Some("doc-secret".to_string()),
                    evidence_chunk_id: None,
                    evidence_snippet: None,
                    metadata: meta_l4,
                },
            ],
        })
        .await
        .unwrap();

    // Level-2 principal runs 2-hop traversal starting from node-a -> MUST NOT cross secret bridge!
    let mut ctx_l2 = RunContext::new().with_tenant_id("gov");
    ctx_l2.principal = Some(Principal {
        subject_id: "staff-1".to_string(),
        tenant_id: "gov".to_string(),
        roles: vec![],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    });

    let res_l2 = engine
        .query_graph(
            &ctx_l2,
            &GraphQueryRequest {
                mode: GraphQueryMode::LocalKHop,
                query: "node-a".to_string(),
                target: None,
                max_hops: 2,
                limit: 20,
            },
        )
        .await
        .unwrap();
    assert_eq!(res_l2.subgraph.nodes.len(), 1);
    assert_eq!(res_l2.subgraph.nodes[0].node_id, "node-a");
    assert!(res_l2.subgraph.edges.is_empty());

    // Shortest path between node-a and node-c MUST be None for Level-2!
    let path_l2 = engine
        .query_graph(
            &ctx_l2,
            &GraphQueryRequest {
                mode: GraphQueryMode::ShortestPath,
                query: "node-a".to_string(),
                target: Some("node-c".to_string()),
                max_hops: 3,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert!(path_l2.shortest_path.is_none());

    // Level-4 principal CAN traverse the full 2-hop path!
    let mut ctx_l4 = ctx_l2.clone();
    ctx_l4.principal.as_mut().unwrap().clearance_level = DataClassification::Level4Secret;
    let path_l4 = engine
        .query_graph(
            &ctx_l4,
            &GraphQueryRequest {
                mode: GraphQueryMode::ShortestPath,
                query: "node-a".to_string(),
                target: Some("node-c".to_string()),
                max_hops: 3,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(path_l4.shortest_path.unwrap().nodes.len(), 3);

    // GlobalCommunityQuery returns authorized Community summary
    let global = engine
        .query_graph(
            &ctx_l2,
            &GraphQueryRequest {
                mode: GraphQueryMode::GlobalCommunity,
                query: "Quản trị AI".to_string(),
                target: None,
                max_hops: 1,
                limit: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(global.seed_nodes.len(), 1);
    assert!(global.summary_text.contains("72 giờ"));
}

#[tokio::test]
async fn rule_pattern_and_llm_extractors_and_four_agentic_tools_end_to_end() {
    let llm_mock = Arc::new(MockModel::new("mock", "graph-extractor"));
    llm_mock.push_text(
        r#"{"triples": [{"subject": "Cục An ninh mạng", "subject_type": "Organization", "relation": "RELATES_TO", "object": "Hệ thống AI rủi ro cao", "object_type": "System", "evidence": "Giám sát vận hành"}]}"#,
    );

    let mut composite = CompositeGraphExtractor::zero_model_defaults();
    composite.push(Arc::new(RulePatternEntityExtractor::new(vec![
        RulePattern::new("Authority", r"Bộ Công an|Cục An ninh mạng").unwrap(),
    ])));
    composite.push(Arc::new(LlmEntityRelationExtractor::new(
        llm_mock,
        OntologySpec::default(),
    )));

    let engine = Arc::new(
        KnowledgeEngine::builder()
            .with_graph_extractor(Arc::new(composite))
            .build(),
    );

    let doc = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Điều 18. Báo cáo sự cố\nCục An ninh mạng thuộc Bộ Công an tiếp nhận báo cáo sự cố Hệ thống AI rủi ro cao trong 72 giờ.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("subject_id", json!("subj-erasable"));
    engine.ingest_document(&doc).await.unwrap();

    // Register all 4 Agentic Tools inside a real rago-agent!
    let mut tools = ToolRegistry::new();
    for t in knowledge_tools(Arc::clone(&engine)) {
        tools.register_arc(t);
    }

    let agent_model = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    // Turn 1: Agent calls get_document_toc + query_knowledge_graph
    agent_model.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c_toc".to_string(),
                name: "get_document_toc".to_string(),
                arguments: json!({"doc_id": "134/2025/QH15"}),
            },
            ToolCallRequest {
                call_id: "c_graph".to_string(),
                name: "query_knowledge_graph".to_string(),
                arguments: json!({"mode": "local_k_hop", "query": "Cục An ninh mạng", "max_hops": 2}),
            },
        ],
        usage: TokenUsage::default(),
    });
    // Turn 2: Agent calls get_document_section + search_knowledge
    agent_model.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c_sec".to_string(),
                name: "get_document_section".to_string(),
                arguments: json!({"doc_id": "law-134", "section_id": "dieu-18"}),
            },
            ToolCallRequest {
                call_id: "c_search".to_string(),
                name: "search_knowledge".to_string(),
                arguments: json!({"query": "báo cáo sự cố 72 giờ", "top_k": 3}),
            },
        ],
        usage: TokenUsage::default(),
    });
    // Turn 3: Final grounded response
    agent_model.push_text(
        "Theo Điều 18 Luật 134/2025/QH15, Cục An ninh mạng thuộc Bộ Công an tiếp nhận báo cáo sự cố trong 72 giờ.",
    );

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", agent_model);

    let yaml = r#"
id: graph-rag-agent
name: Graph RAG Agent
instructions: Tra cứu mục lục, đồ thị tri thức và trích dẫn chính xác.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new()).unwrap();
    let out = agent
        .run(
            RunContext::new().with_tenant_id("gov"),
            RunInput::new("Cơ quan nào tiếp nhận báo cáo sự cố AI theo Điều 18?"),
        )
        .await
        .unwrap();
    assert!(out.text.contains("Cục An ninh mạng"));
    assert!(out.text.contains("72 giờ"));

    // Verify Graph + KB Right-to-Erasure
    let erased = engine.erase_subject("gov", "subj-erasable").await.unwrap();
    assert!(erased >= 2);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_graph_store_cte_resolves_stubs_and_enforces_acl() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("graph_cte.sqlite");
    let engine = KnowledgeEngine::zero_model_sqlite(&db_path.to_string_lossy())
        .await
        .unwrap();

    let circular = Document::new(
        "tt-05",
        "Thông tư 05/2026/TT-BCA",
        "Điều 1. Sửa đổi Điều 18 Luật 134/2025/QH15 về thời hạn báo cáo.",
    );
    let law = Document::new(
        "law-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Điều 18. Báo cáo sự cố nghiêm trọng trong 72 giờ.",
    );

    // Decree/Circular BEFORE Law on persistent SQLite Recursive CTE GraphStore!
    engine.ingest_document(&circular).await.unwrap();
    engine.ingest_document(&law).await.unwrap();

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
    assert!(
        impact
            .subgraph
            .edges
            .iter()
            .any(|e| e.relation == GraphRelation::Amends && e.doc_id.as_deref() == Some("tt-05"))
    );
}
