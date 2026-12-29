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
    Document, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder, SearchKnowledgeTool,
};
use rago_provider::ProviderRegistry;
use serde_json::json;

/// Sample Enterprise Doc-ACL `RagFilterHook` enforcing `tenant_id`, `department`, and `clearance_level`.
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

        if let Some(ref principal) = ctx.principal {
            let max_level = i64::from(u8::from(principal.clearance_level));
            clauses.push(MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: max_level,
            });
            if !principal.department_ids.is_empty() {
                clauses.push(MetadataFilter::In {
                    field: "department".to_string(),
                    values: principal.department_ids.clone(),
                });
            }
        } else {
            clauses.push(MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: 1,
            });
        }

        Ok(MetadataFilter::And(clauses))
    }
}

#[tokio::test]
async fn pre_filtered_rag_never_retrieves_unauthorized_confidential_docs() {
    let store = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::new(128));
    let kb =
        KnowledgeBase::new(store.clone(), embedder).with_filter_hook(Arc::new(ClearanceAclHook));

    // Ingest a Level-4 SECRET document whose text matches the query 100% identically!
    let secret_doc = Document::new(
        "doc-secret",
        "Kế hoạch Mật Quốc phòng",
        "Điều 1. Quy trình mã hóa lõi mật cấp 4 tuyệt đối bảo mật.",
    )
    .with_meta("tenant_id", json!("ministry"))
    .with_meta("department", json!("legal"))
    .with_meta("clearance_level", json!(4));

    // Ingest a Level-2 INTERNAL document for the same department.
    let internal_doc = Document::new(
        "doc-internal",
        "Hướng dẫn Luật AI nội bộ",
        "Điều 1. Quy trình phân loại rủi ro AI nội bộ cấp 2 cho chuyên viên pháp chế.",
    )
    .with_meta("tenant_id", json!("ministry"))
    .with_meta("department", json!("legal"))
    .with_meta("clearance_level", json!(2));

    kb.ingest_document(&secret_doc).await.unwrap();
    kb.ingest_document(&internal_doc).await.unwrap();

    // Principal with Level-2 clearance queries the EXACT text of the Level-4 secret doc!
    let mut ctx_l2 = RunContext::new().with_tenant_id("ministry");
    ctx_l2.principal = Some(Principal {
        subject_id: "nv-01".to_string(),
        tenant_id: "ministry".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec!["legal".to_string()],
        clearance_level: DataClassification::Level2Internal,
    });

    let hits = kb
        .search(
            &ctx_l2,
            &KnowledgeQuery {
                text: "Quy trình mã hóa lõi mật cấp 4 tuyệt đối bảo mật".to_string(),
                top_k: 5,
                namespace: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "doc-internal");
    assert!(
        hits.iter().all(|h| h.doc_id != "doc-secret"),
        "Level-4 secret document MUST NEVER be returned to Level-2 principal!"
    );

    // Principal with Level-4 clearance CAN retrieve both, with exact-match doc-secret ranked #1.
    let mut ctx_l4 = ctx_l2.clone();
    if let Some(ref mut p) = ctx_l4.principal {
        p.clearance_level = DataClassification::Level4Secret;
    }
    let hits_l4 = kb
        .search(
            &ctx_l4,
            &KnowledgeQuery {
                text: "Quy trình mã hóa lõi mật cấp 4 tuyệt đối bảo mật".to_string(),
                top_k: 5,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(hits_l4.len(), 2);
    assert_eq!(hits_l4[0].doc_id, "doc-secret");
}

#[tokio::test]
async fn auto_rag_and_agentic_search_knowledge_and_subject_erasure() {
    let store = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::new(128));
    let kb = Arc::new(
        KnowledgeBase::new(store.clone(), embedder).with_filter_hook(Arc::new(ClearanceAclHook)),
    );

    let doc_a = Document::new(
        "citizen-a-doc",
        "Hồ sơ công dân A",
        "Điều 5. Quyền xóa dữ liệu cá nhân theo Luật BVDLCN 91/2025/QH15.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("subject_id", json!("citizen-a"))
    .with_meta("clearance_level", json!(1));

    let doc_b = Document::new(
        "citizen-b-doc",
        "Hồ sơ công dân B",
        "Điều 6. Hồ sơ giữ nguyên của công dân B.",
    )
    .with_meta("tenant_id", json!("gov"))
    .with_meta("subject_id", json!("citizen-b"))
    .with_meta("clearance_level", json!(1));

    kb.ingest_document(&doc_a).await.unwrap();
    kb.ingest_document(&doc_b).await.unwrap();

    // 1. Auto-RAG augments RunInput
    let ctx = RunContext::new().with_tenant_id("gov");
    let augmented = kb
        .augment_input(&ctx, RunInput::new("Quyền xóa dữ liệu cá nhân"), 2)
        .await
        .unwrap();
    assert!(augmented.message.contains("[Retrieved Knowledge Context]"));
    assert!(augmented.message.contains("91/2025/QH15"));

    // 2. Agentic RAG via `search_knowledge` tool inside `rago-agent`
    let mut tools = ToolRegistry::new();
    tools.register(SearchKnowledgeTool::new(Arc::clone(&kb)));

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_rag".to_string(),
            name: "search_knowledge".to_string(),
            arguments: json!({"query": "Luật BVDLCN 91/2025", "top_k": 2}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Theo Điều 5 Luật BVDLCN 91/2025/QH15, công dân có quyền yêu cầu xóa dữ liệu.");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock.clone());

    let yaml = r#"
id: rag-agent
name: RAG Agent
instructions: Tra cứu kho tri thức nội bộ trước khi trả lời.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new()).unwrap();
    let out = agent
        .run(
            ctx.clone(),
            RunInput::new("Công dân có quyền xóa dữ liệu không?"),
        )
        .await
        .unwrap();
    assert!(out.text.contains("91/2025/QH15"));

    // 3. Right-to-Erasure deletes ONLY citizen-a vectors, keeping citizen-b intact!
    let erased = kb.erase_subject("gov", "citizen-a").await.unwrap();
    assert_eq!(erased, 1);
    assert_eq!(store.len(), 1);
}
