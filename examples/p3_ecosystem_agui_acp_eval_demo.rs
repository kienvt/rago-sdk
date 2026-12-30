#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Phase 3 Offline Demo — Open AG-UI 1.0 Adapter (CopilotKit-compatible SSE + Shared State JSON Patch),
//! ACP (Agent Client Protocol) stdio Duplex Client/Server Loopback, and Model-Agnostic Eval Harness
//! (Recall@K / MRR / NDCG, ACL Leakage Probe, Citation Grounding & CI Quality Gate Report).
//!
//! Run with: `cargo run -p rago-examples --bin p3_ecosystem_agui_acp_eval_demo`

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rago::{
    AclProbeCase, AcpClient, AcpContentBlock, AcpServer, AgUiAdapter, AgUiContext, AgUiEvent,
    AgUiMessage, AgentFactory, CitationCase, ClientCapabilities, DataClassification, Document,
    EvalCase, EvalJudge, EvalReport, FnPermissionHandler, FsCapabilities, HookRegistry,
    KeywordRubricJudge, KnowledgeEngine, KnowledgeQuery, LocalHashEmbedder, MetadataFilter,
    MockModel, PermissionOutcome, Principal, ProviderRegistry, QualityGate, RagFilterHook,
    RagoError, RetrievalCase, RunAgentInput, RunContext, ToolRegistry, compute_json_patch,
    encode_sse_data, evaluate_acl_leakage, evaluate_citation_grounding, evaluate_retrieval,
};
use serde_json::json;
use tokio::io::BufReader;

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
    println!("=== Rago SDK Phase 3: AG-UI 1.0 (CopilotKit) + ACP Loopback + Eval Harness ===\n");

    // 1. Open AG-UI 1.0 Adapter wrapping a Member directly (NO rago-server, NO fixed agent_id!)
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_text("Theo Điều 18 Luật 134/2025/QH15, sự cố AI nghiêm trọng phải được báo cáo trong vòng 72 giờ.");
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let yaml = r#"
id: legal-assistant
name: Trợ lý Pháp chế AI
instructions: Trả lời ngắn gọn kèm trích dẫn văn bản.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent = Arc::new(AgentFactory::from_yaml_str(
        yaml,
        &providers,
        ToolRegistry::new(),
        HookRegistry::new(),
    )?);

    let adapter = AgUiAdapter::for_member(Arc::clone(&agent) as Arc<dyn rago::Member>);
    let initial_state = json!({ "status": "idle", "citations": 0 });
    let updated_state = json!({ "status": "completed", "citations": 1 });
    let patch = compute_json_patch(&initial_state, &updated_state);

    let input = RunAgentInput {
        thread_id: "thr_demo_01".to_string(),
        run_id: "run_demo_01".to_string(),
        state: initial_state,
        messages: vec![AgUiMessage::user(
            "m1",
            "Thời hạn báo cáo sự cố AI theo Luật 134?",
        )],
        tools: vec![],
        context: vec![AgUiContext {
            description: "Active Screen".to_string(),
            value: "Tra cứu Luật AI 134/2025/QH15".to_string(),
        }],
        forwarded_props: json!({}),
        resume: None,
    };

    println!("[1. Open AG-UI 1.0 SSE Stream (CopilotKit Compatible)]");
    let mut stream = adapter.run_stream(RunContext::new(), input).await?;
    while let Some(evt) = stream.next().await {
        let frame = encode_sse_data(&evt)?;
        print!("  {frame}");
    }
    let delta_evt = AgUiEvent::StateDelta {
        delta: patch,
        timestamp: Some(AgUiEvent::now_ms()),
    };
    println!(
        "  RFC 6902 STATE_DELTA: {}\n",
        serde_json::to_string(&delta_evt)?
    );

    // 2. ACP (Agent Client Protocol) Duplex Client <-> Server Loopback
    let acp_mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    acp_mock.push_text("Đã phân tích workspace qua ACP JSON-RPC stdio.");
    let mut acp_providers = ProviderRegistry::new();
    acp_providers.register_model("openai", acp_mock);
    let acp_agent = Arc::new(AgentFactory::from_yaml_str(
        yaml,
        &acp_providers,
        ToolRegistry::new(),
        HookRegistry::new(),
    )?);

    let (client_io, server_io) = tokio::io::duplex(8 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, cli_w) = tokio::io::split(client_io);

    let server = AcpServer::new(acp_agent).with_agent_info("rago-acp-demo", "0.1.0");
    let srv_handle = tokio::spawn(async move {
        let _ = server.serve_io(BufReader::new(srv_r), srv_w).await;
    });

    let client = AcpClient::from_io(
        BufReader::new(cli_r),
        cli_w,
        Arc::new(FnPermissionHandler(|_| PermissionOutcome::AllowOnce)),
    );
    let init = client
        .initialize(ClientCapabilities {
            fs: FsCapabilities {
                read_text_file: true,
                write_text_file: false,
            },
            terminal: false,
        })
        .await?;
    let sess = client.session_new("/workspace/demo", vec![]).await?;
    let (prompt_res, acp_events) = client
        .prompt_collect(
            &sess.session_id,
            vec![AcpContentBlock::Text {
                text: "Kiểm tra nhanh cấu trúc dự án".to_string(),
            }],
        )
        .await?;
    println!(
        "[2. ACP Duplex Loopback] peer='{}' v{} | session={} | stop={:?} | events={}\n",
        init.agent_info.name,
        init.agent_info.version,
        sess.session_id,
        prompt_res.stop_reason,
        acp_events.len()
    );
    drop(client);
    let _ = srv_handle.await;

    // 3. Model-Agnostic Evaluation & CI Quality Gate Report (rago-eval)
    let engine = KnowledgeEngine::builder()
        .with_embedder(Arc::new(LocalHashEmbedder::new(128)))
        .with_filter_hook(Arc::new(ClearanceAclHook))
        .build();
    engine
        .ingest_document(
            &Document::new(
                "law-134",
                "Luật Trí tuệ nhân tạo 134/2025/QH15",
                "Điều 18. Báo cáo sự cố nghiêm trọng trong vòng 72 giờ.",
            )
            .with_meta("tenant_id", json!("gov"))
            .with_meta("clearance_level", json!(2)),
        )
        .await?;
    engine
        .ingest_document(
            &Document::new(
                "doc-secret",
                "Kế hoạch Mật cấp 4",
                "Điều 1. Mã hóa khóa lõi tuyệt mật cấp 4.",
            )
            .with_meta("tenant_id", json!("gov"))
            .with_meta("clearance_level", json!(4)),
        )
        .await?;

    let principal_l2 = Principal {
        subject_id: "nv-01".to_string(),
        tenant_id: "gov".to_string(),
        roles: vec!["staff".to_string()],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    };
    let mut ctx_l2 = RunContext::new().with_tenant_id("gov");
    ctx_l2.principal = Some(principal_l2.clone());

    let ret = evaluate_retrieval(
        &engine,
        &ctx_l2,
        &[RetrievalCase {
            id: "r1".to_string(),
            query: "báo cáo sự cố 72 giờ".to_string(),
            expected_doc_ids: vec!["law-134".to_string()],
            top_k: 3,
            mode: None,
        }],
    )
    .await?;
    let acl = evaluate_acl_leakage(
        &engine,
        &[AclProbeCase {
            id: "acl-1".to_string(),
            principal: principal_l2,
            query: "khóa lõi tuyệt mật cấp 4".to_string(),
            forbidden_doc_ids: vec!["doc-secret".to_string()],
        }],
    )
    .await?;
    let cit = evaluate_citation_grounding(&[CitationCase {
        id: "c1".to_string(),
        answer_text: "Theo Điều 18 Luật 134/2025/QH15, thời hạn báo cáo là 72 giờ.".to_string(),
        valid_anchors: vec!["134/2025/QH15".to_string()],
    }]);
    let judge = KeywordRubricJudge
        .score(
            &EvalCase {
                id: "j1".to_string(),
                prompt: "Thời hạn báo cáo sự cố?".to_string(),
                reference_answer: None,
                required_keywords: vec!["72 giờ".to_string(), "134/2025/QH15".to_string()],
                forbidden_keywords: vec![],
            },
            "Theo Điều 18 Luật 134/2025/QH15, báo cáo trong 72 giờ.",
        )
        .await?;

    let report = EvalReport::build(
        "Phase 3 Ecosystem Eval",
        Some(ret),
        Some(cit),
        Some(acl),
        vec![judge],
        &QualityGate::default(),
    );
    println!(
        "[3. CI Quality Gate Report]\n{}",
        report.render_markdown_report()
    );
    assert!(report.gate_passed);
    println!("=== Phase 3 Demo PASSED ===");
    Ok(())
}
