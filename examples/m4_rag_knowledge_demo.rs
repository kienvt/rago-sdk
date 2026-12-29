use std::sync::Arc;

use async_trait::async_trait;
use rago::{
    AgentFactory, DataClassification, Document, HookRegistry, InMemoryVectorStore, KnowledgeBase,
    KnowledgeQuery, LocalHashEmbedder, Member, MetadataFilter, MockModel, ModelResponse, Principal,
    ProviderRegistry, RagFilterHook, RagoError, RunContext, RunInput, SearchKnowledgeTool,
    StructuralChunker, TokenUsage, ToolCallRequest, ToolRegistry,
};
use serde_json::json;

/// Pre-Filtered RAG Hook enforcing tenant + department + clearance_level BEFORE vector search.
struct GovDocAclHook;

#[async_trait]
impl RagFilterHook for GovDocAclHook {
    async fn build_filter(
        &self,
        ctx: &RunContext,
        _query: &KnowledgeQuery,
    ) -> Result<MetadataFilter, RagoError> {
        let mut filters = vec![MetadataFilter::Equals {
            field: "tenant_id".to_string(),
            value: ctx.tenant_id.clone(),
        }];
        if let Some(ref p) = ctx.principal {
            filters.push(MetadataFilter::LteInt {
                field: "clearance_level".to_string(),
                value: i64::from(u8::from(p.clearance_level)),
            });
            if !p.department_ids.is_empty() {
                filters.push(MetadataFilter::In {
                    field: "department".to_string(),
                    values: p.department_ids.clone(),
                });
            }
        }
        Ok(MetadataFilter::And(filters))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("==============================================================");
    println!("  Rago SDK — Pre-Filtered RAG & Knowledge Base Demo (M4)");
    println!("==============================================================\n");

    let store = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::new(128));
    let kb = Arc::new(
        KnowledgeBase::new(store, embedder)
            .with_chunker(StructuralChunker::new(600, 80))
            .with_filter_hook(Arc::new(GovDocAclHook)),
    );

    // 1. Ingest Vietnamese legal documents with different clearance levels
    let doc_public = Document::new(
        "luat-ai-134",
        "Luật Trí tuệ nhân tạo 134/2025/QH15",
        "Điều 1. Phân loại rủi ro AI\nHệ thống AI phân thành 3 mức rủi ro: Thấp, Trung bình, Cao.\n\nĐiều 2. Cảnh báo sự cố 72 giờ\nSự cố AI nghiêm trọng phải báo cáo trong vòng 72 giờ.",
    )
    .with_meta("tenant_id", json!("bo-khcn"))
    .with_meta("department", json!("phap-che"))
    .with_meta("clearance_level", json!(1));

    let doc_secret = Document::new(
        "mat-cap-4",
        "Tài liệu Mật Cấp 4 — Hạ tầng Trọng yếu",
        "Điều 1. Phân loại rủi ro AI cấp mật 4 dành riêng cho Ban Cơ yếu.",
    )
    .with_meta("tenant_id", json!("bo-khcn"))
    .with_meta("department", json!("phap-che"))
    .with_meta("clearance_level", json!(4));

    let c1 = kb.ingest_document(&doc_public).await?;
    let c2 = kb.ingest_document(&doc_secret).await?;
    println!(
        "[1/3] Đã nạp tài liệu tiếng Việt với StructuralChunker (Điều/Khoản): {} + {} chunks\n",
        c1, c2
    );

    // 2. Pre-Filtered RAG verification: Level-2 staff MUST NOT see Level-4 secret doc!
    let mut ctx_staff = RunContext::new().with_tenant_id("bo-khcn");
    ctx_staff.principal = Some(Principal {
        subject_id: "chuyen-vien-01".to_string(),
        tenant_id: "bo-khcn".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec!["phap-che".to_string()],
        clearance_level: DataClassification::Level2Internal,
    });

    println!(
        "[2/3] Kiểm chứng Pre-Filter ACL (Chuyên viên Cấp 2 truy vấn từ khóa tài liệu Mật Cấp 4):"
    );
    let hits = kb
        .search(
            &ctx_staff,
            &KnowledgeQuery {
                text: "Phân loại rủi ro AI cấp mật 4 Ban Cơ yếu".to_string(),
                top_k: 5,
                namespace: None,
            },
        )
        .await?;
    for h in &hits {
        println!(
            "  - Hit: doc_id={} clearance={} score={:.3}",
            h.doc_id, h.metadata["clearance_level"], h.score
        );
    }
    let leaked = hits.iter().any(|h| h.doc_id == "mat-cap-4");
    println!(
        "  Tài liệu Mật Cấp 4 có bị lọt không? {leaked} (an toàn: {})\n",
        !leaked
    );

    // 3. Agentic RAG (`search_knowledge`) inside `rago-agent`
    println!("[3/3] Agentic RAG (Agent tự gọi tool `search_knowledge` theo quyền phiên):");
    let mut tools = ToolRegistry::new();
    tools.register(SearchKnowledgeTool::new(Arc::clone(&kb)));

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "c_rag".to_string(),
            name: "search_knowledge".to_string(),
            arguments: json!({"query": "Cảnh báo sự cố 72 giờ", "top_k": 2}),
        }],
        usage: TokenUsage::default(),
    });
    mock.push_text("Theo Điều 2 Luật Trí tuệ nhân tạo 134/2025/QH15, sự cố AI nghiêm trọng phải báo cáo trong vòng 72 giờ ✅");

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let agent = AgentFactory::from_yaml_file(
        "configs/agent.example.yaml",
        &providers,
        tools,
        HookRegistry::new(),
    )?;
    let out = agent
        .run(
            ctx_staff,
            RunInput::new("Thời hạn báo cáo sự cố AI nghiêm trọng là bao lâu?"),
        )
        .await?;
    println!("  Agent output: {}", out.text);

    println!("\n=== M4 Pre-Filtered RAG Demo hoàn tất 100% ===");
    Ok(())
}
