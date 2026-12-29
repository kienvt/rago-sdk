#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Milestone 6 End-to-End Demo:
//! Demonstrates `rago-enterprise` (Hybrid/Air-Gapped routing, Doc-ACL, Multi-Level HITL,
//! `blake3` Tamper-Evident Audit Chain + SIEM CEF/Syslog) AND `rago-gov-vn`
//! (Luật AI 134/2025 High-Risk HITL + Watermark + 72h Alert, Luật ANDL 39/2026 High-Water Mark,
//! Luật BVDLCN 91/2025 VN PII Pack + Right-to-Erasure, and Strict Grounded Citation Mode).

use std::collections::BTreeMap;
use std::sync::Arc;

use rago::enterprise::{
    ApprovalDecisionStep, ApprovalStage, CompositeRagFilter, DocAclConfig, DocAclRagFilter,
    HybridModelRouter, HybridRouterConfig, InMemorySiemSink, MultiLevelHitlChain, SiemFormat,
    TamperEvidentAuditConfig, TamperEvidentAuditExporter, verify_audit_chain,
};
use rago::gov_vn::{
    AiLawComplianceHook, AiLawConfig, CompositeComplianceHook, EffectiveStatus, MemoryIncidentSink,
    RightToErasureService, SovereignDataConfig, SovereignDataRouter, StrictGroundedConfig,
    StrictGroundedGuard, VnAdminDocMetadata, VnAdminDocsConfig, VnAdminDocsRagFilter,
    VnPiiDetectorPlugin,
};
use rago::{
    Agent, AgentSpec, AiRiskTier, AuditExporter, AuditRecord, DataClassification, Document,
    HookRegistry, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder, MaskVault, Member,
    Message, MockModel, Model, ModelResponse, ModelRouterHook, ModelSpec, Principal, RouteRequest,
    RunContext, RunInput, SearchKnowledgeTool, SqliteStore, ToolCallRequest, ToolRegistry,
    UnmaskPolicy, VectorRecord, VectorStore,
};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=========================================================================");
    println!("  Rago SDK — Milestone 6 Enterprise & Gov-VN Compliance Showcase");
    println!("=========================================================================\n");

    // 1. Air-Gapped + Sovereign High-Water Mark Model Routing
    let airgap_router = HybridModelRouter::new(HybridRouterConfig {
        enabled: true,
        air_gapped_only: true,
        allowed_internal_hosts: vec!["*.internal.gov.vn".to_string()],
        provider_endpoints: BTreeMap::from([
            (
                "openai-compat".to_string(),
                "https://vllm.internal.gov.vn/v1".to_string(),
            ),
            (
                "openai".to_string(),
                "https://api.openai.com/v1".to_string(),
            ),
        ]),
        on_prem_provider: "openai-compat".to_string(),
        on_prem_model_id: "qwen2.5-72b-gov".to_string(),
        on_prem_min_classification: DataClassification::Level3Confidential,
        tenant_routes: BTreeMap::new(),
    });
    let route = airgap_router
        .select_route(
            &RunContext::new(),
            &RouteRequest {
                default_provider: "openai".to_string(),
                default_model_id: "gpt-4o".to_string(),
                data_classification: DataClassification::Level3Confidential,
                tenant_id: "bo-tttt".to_string(),
            },
        )
        .await?;
    println!(
        "[1] Air-Gapped Hybrid Router -> provider={} model={} on_prem_only={}",
        route.provider_id, route.model_id, route.on_prem_only
    );

    // 2. Enterprise RAG Doc-ACL + VN Admin Docs Effective-Only Pre-Filter
    let vectors = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::new(64));
    let combined_filter = Arc::new(CompositeRagFilter::new(vec![
        Arc::new(DocAclRagFilter::new(DocAclConfig::default())),
        Arc::new(VnAdminDocsRagFilter::new(VnAdminDocsConfig::default())),
    ]));
    let kb =
        Arc::new(KnowledgeBase::new(vectors.clone(), embedder).with_filter_hook(combined_filter));

    let mut effective_doc = Document::new(
        "luat-ai-2025",
        "Luật AI 134/2025/QH15",
        "Điều 18. Hệ thống AI rủi ro cao phải có cơ chế giám sát con người và gắn nhãn nhận diện AI.",
    );
    effective_doc.metadata = VnAdminDocMetadata {
        doc_number: "134/2025/QH15".to_string(),
        issued_date: "2025-06-20".to_string(),
        effective_status: EffectiveStatus::Effective,
        issuing_authority: "Quốc hội".to_string(),
        article: Some("Điều 18".to_string()),
        clause: Some("Khoản 1".to_string()),
        point: None,
        data_classification: DataClassification::Level3Confidential,
    }
    .to_vector_metadata();
    effective_doc
        .metadata
        .insert("tenant_id".to_string(), json!("bo-tttt"));
    effective_doc
        .metadata
        .insert("department_id".to_string(), json!("phap-che"));
    effective_doc
        .metadata
        .insert("visibility".to_string(), json!("restricted"));
    kb.ingest_document(&effective_doc).await?;

    // 3. VN PII Pack (Luật BVDLCN 91/2025/QH15) Masking & Unmasking
    let raw_citizen = "Công dân Nguyễn Văn A, CCCD 001095012345, MST 0101234567, BHYT DN4010123456789, biển số 30K-123.45, STK Vietcombank 0011004567890.";
    let mut vault = MaskVault::new().with_plugins(vec![Arc::new(VnPiiDetectorPlugin::default())]);
    let masked = vault.mask(raw_citizen);
    println!("[2] VN PII Pack Masked -> {masked}");
    assert_eq!(
        vault.unmask(&masked, UnmaskPolicy::UnmaskAuthorized),
        raw_citizen
    );

    // 4. Multi-Level HITL Chain (Manager -> Security Officer)
    let mut hitl = MultiLevelHitlChain::new(
        "cp-demo-1",
        vec![
            ApprovalStage {
                level: 1,
                required_role: "manager".to_string(),
                label: "Trưởng phòng".to_string(),
            },
            ApprovalStage {
                level: 2,
                required_role: "security_officer".to_string(),
                label: "Cán bộ An ninh mạng".to_string(),
            },
        ],
    );
    let mgr = Principal {
        subject_id: "truong-phong".to_string(),
        tenant_id: "bo-tttt".to_string(),
        roles: vec!["manager".to_string()],
        department_ids: vec!["phap-che".to_string()],
        clearance_level: DataClassification::Level3Confidential,
    };
    let ciso = Principal {
        subject_id: "an-ninh-mang".to_string(),
        tenant_id: "bo-tttt".to_string(),
        roles: vec!["security_officer".to_string()],
        department_ids: vec!["an-ninh".to_string()],
        clearance_level: DataClassification::Level4Secret,
    };
    let s1 = hitl.submit_decision(&mgr, ApprovalDecisionStep::Approve { comment: None })?;
    let s2 = hitl.submit_decision(&ciso, ApprovalDecisionStep::Approve { comment: None })?;
    println!("[3] Multi-Level HITL -> Stage 1: {s1:?} | Stage 2: {s2:?}");

    // 5. End-to-End Gov-VN Agent: Dynamic HWM + Strict Grounded Citation + AI Watermark + 72h Alert
    let incident_sink = Arc::new(MemoryIncidentSink::new());
    let cef_sink = Arc::new(InMemorySiemSink::new(SiemFormat::Cef));
    let audit_exporter = Arc::new(
        TamperEvidentAuditExporter::new(TamperEvidentAuditConfig::default())
            .with_siem_sink(cef_sink.clone()),
    );

    let mock = MockModel::new("openai", "gpt-4o-mini");
    mock.push_response(ModelResponse {
        thinking: None,
        text: String::new(),
        tool_calls: vec![ToolCallRequest {
            call_id: "rag-call-1".to_string(),
            name: "search_knowledge".to_string(),
            arguments: json!({"query": "Hệ thống AI rủi ro cao"}),
        }],
        usage: Default::default(),
    });
    mock.push_text(
        "Theo Điều 18 Luật 134/2025/QH15, hệ thống AI rủi ro cao phải có giám sát con người và gắn nhãn nhận diện AI.",
    );
    mock.push_text("Câu trả lời phỏng đoán không có căn cứ văn bản.");

    let mut tools = ToolRegistry::new();
    tools.register(SearchKnowledgeTool::new(kb));

    let hooks = HookRegistry::new()
        .with_model_router(Arc::new(SovereignDataRouter::new(
            SovereignDataConfig::default(),
        )))
        .with_compliance(Arc::new(CompositeComplianceHook::new(vec![
            Arc::new(
                AiLawComplianceHook::new(AiLawConfig::default())
                    .with_incident_sink(incident_sink.clone()),
            ),
            Arc::new(StrictGroundedGuard::new(StrictGroundedConfig::default())),
        ])))
        .with_audit_exporter(audit_exporter.clone())
        .with_pii_detector(Arc::new(VnPiiDetectorPlugin::default()));

    let spec = AgentSpec {
        id: "gov-legal-assistant".to_string(),
        name: "Trợ lý Pháp lý Công vụ".to_string(),
        brand_name: "Rago Gov-VN".to_string(),
        instructions: "Trả lời câu hỏi pháp lý dựa trên văn bản quy phạm còn hiệu lực.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "gpt-4o-mini".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        },
        tools: vec!["search_knowledge".to_string()],
        mcp_servers: vec![],
        skills: vec![],
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: AiRiskTier::Medium,
        data_classification: DataClassification::Level1Public,
        strict_grounded: true,
    };

    let model: Arc<dyn Model> = Arc::new(mock);
    let agent = Agent::new(spec, model, tools, hooks);

    let mut ctx1 = RunContext::new().with_tenant_id("bo-tttt");
    ctx1.principal = Some(mgr.clone());
    let grounded_out = agent
        .run(
            ctx1,
            RunInput::new("Yêu cầu đối với hệ thống AI rủi ro cao?"),
        )
        .await?;
    println!(
        "[4] Grounded Answer + Watermark:\n{}\n    verified_citations={:?}",
        grounded_out.text,
        grounded_out.metadata.get("rago.gov_vn.verified_citations")
    );

    let mut ctx2 = RunContext::new().with_tenant_id("bo-tttt");
    ctx2.principal = Some(mgr);
    let refused_out = agent
        .run(ctx2, RunInput::new("Hỏi nội dung ngoài cơ sở dữ liệu"))
        .await?;
    println!(
        "[5] Strict Grounded Refusal (grounded_refusal={:?}):\n{}",
        refused_out.metadata.get("rago.gov_vn.grounded_refusal"),
        refused_out.text
    );

    // 6. Right-to-Erasure (SQLite + VectorStore + Anonymized Certificate)
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
    storage
        .append_message_with_subject(
            "s-citizen-1",
            "bo-tttt",
            Some("citizen-001095012345"),
            &Message::user("Yêu cầu tra cứu hồ sơ"),
        )
        .await?;
    vectors
        .upsert(vec![VectorRecord {
            id: "v-citizen-1".to_string(),
            doc_id: "hs-1".to_string(),
            text: "Hồ sơ công dân".to_string(),
            embedding: vec![1.0; 64],
            metadata: BTreeMap::from([
                ("tenant_id".to_string(), json!("bo-tttt")),
                ("subject_id".to_string(), json!("citizen-001095012345")),
            ]),
        }])
        .await?;

    let erasure = RightToErasureService::new(storage, Some(vectors), audit_exporter.clone());
    let (report, cert) = erasure
        .erase_subject("bo-tttt", "citizen-001095012345")
        .await?;
    println!(
        "[6] Right-to-Erasure -> deleted msgs={} vectors={} | cert_hash={}...",
        report.messages_deleted,
        report.vectors_deleted,
        &cert.subject_hash[..16]
    );

    // 7. Tamper-Evident blake3 Audit Hash-Chain Verification + SIEM CEF
    audit_exporter
        .export(&AuditRecord::new(
            "bo-tttt",
            "demo-run",
            "gov-legal-assistant",
            "demo_complete",
            "ok",
        ))
        .await?;
    let chain = audit_exporter.entries()?;
    verify_audit_chain(&chain)?;
    let mut tampered = chain.clone();
    tampered[0].record.outcome = "tampered".to_string();
    assert!(verify_audit_chain(&tampered).is_err());
    println!(
        "[7] blake3 Audit Hash-Chain -> {} entries verified OK; 1-byte tamper detected 100%! Sample CEF:\n    {}",
        chain.len(),
        cef_sink.payloads()?.first().cloned().unwrap_or_default()
    );

    println!("\n=== Milestone 6 Enterprise & Gov-VN Demo Completed Successfully ===");
    Ok(())
}
