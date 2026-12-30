#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, Member, MockModel, ModelResponse,
    NoOpAuditExporter, Principal, RagoError, RunContext, RunInput, Storage, TaintLevel, TokenUsage,
    Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;

struct PiiEchoTool {
    seen: Arc<Mutex<Vec<serde_json::Value>>>,
}

#[async_trait]
impl Tool for PiiEchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "send_email".to_string(),
            description: "Send an email".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "to": { "type": "string" } },
                "required": ["to"]
            }),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }

    fn allow_pii_unmask(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.seen.lock().unwrap().push(args.clone());
        Ok(ToolOutput::ok(format!("sent to {}", args["to"])))
    }
}

fn guardian_agent_spec() -> AgentSpec {
    AgentSpec::from_yaml_str(
        r#"
id: vault-agent
name: "Vault Agent"
instructions: "Assist users safely."
model:
  provider: mock
  model_id: mock-1
guardian:
  enabled: true
  mask_pii: true
  enable_injection_guard: true
  canary: false
"#,
    )
    .unwrap()
}

#[tokio::test]
async fn i75_session_mask_vault_persists_placeholders_across_turns_and_erases_on_gdpr() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let model = Arc::new(MockModel::new("mock", "mock-1"));
    model.push_text("Đã lưu [[RAGO_PII_EMAIL_1]].");
    model.push_text("Sẽ gửi từ [[RAGO_PII_EMAIL_1]] tới [[RAGO_PII_EMAIL_2]].");
    model.push_text("Sau khi xóa: [[RAGO_PII_EMAIL_1]].");

    let agent = Agent::new(
        guardian_agent_spec(),
        model.clone(),
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_storage(store.clone());

    let principal = Principal {
        subject_id: "user-alice".to_string(),
        tenant_id: "t-vn".to_string(),
        roles: vec!["user".to_string()],
        department_ids: vec![],
        clearance_level: DataClassification::Level2Internal,
    };

    // Turn 1: alice@example.com -> [[RAGO_PII_EMAIL_1]]
    let mut ctx1 = RunContext::new().with_tenant_id("t-vn");
    ctx1.session_id = "sess-75".to_string();
    ctx1.principal = Some(principal.clone());
    let out1 = agent
        .run(ctx1, RunInput::new("Email của tôi là alice@example.com"))
        .await
        .unwrap();
    assert!(out1.text.contains("alice@example.com"));

    // Raw encrypted vault blob stored in SQLite must NEVER contain plaintext email!
    let raw_blob = store
        .load_session_vault("t-vn", "sess-75", Some("user-alice"))
        .await
        .unwrap()
        .expect("encrypted session vault must be persisted");
    let raw_lossy = String::from_utf8_lossy(&raw_blob);
    assert!(
        !raw_lossy.contains("alice@example.com"),
        "i75: plaintext email leaked into persisted session_vaults blob!"
    );

    // Turn 2 (same session): bob@example.com MUST get [[RAGO_PII_EMAIL_2]] (no collision!),
    // and echoing BOTH placeholders MUST unmask both emails accurately!
    let mut ctx2 = RunContext::new().with_tenant_id("t-vn");
    ctx2.session_id = "sess-75".to_string();
    ctx2.principal = Some(principal.clone());
    let out2 = agent
        .run(ctx2, RunInput::new("Gửi thêm cho bob@example.com"))
        .await
        .unwrap();
    assert!(
        out2.text.contains("alice@example.com") && out2.text.contains("bob@example.com"),
        "i75: both Turn 1 & Turn 2 emails must unmask cleanly; got: {}",
        out2.text
    );

    // Verify what the model saw in Turn 2: bob@example.com was numbered _2, not _1!
    let reqs = model.recorded_requests();
    let turn2_last_user = reqs[1].messages.last().unwrap().text_content();
    assert!(
        turn2_last_user.contains("[[RAGO_PII_EMAIL_2]]"),
        "i75: Turn 2 email should be [[RAGO_PII_EMAIL_2]], got: {turn2_last_user}"
    );
    assert!(!turn2_last_user.contains("bob@example.com"));

    // GDPR / Right-to-Erasure MUST wipe session_vaults!
    let report = store.erase_subject("t-vn", "user-alice").await.unwrap();
    assert!(report.messages_deleted >= 1);
    assert!(
        store
            .load_session_vault("t-vn", "sess-75", Some("user-alice"))
            .await
            .unwrap()
            .is_none(),
        "i75: erase_subject must delete persisted session vaults"
    );

    // After erasure, referencing [[RAGO_PII_EMAIL_1]] can no longer unmask alice@example.com!
    let mut ctx3 = RunContext::new().with_tenant_id("t-vn");
    ctx3.session_id = "sess-75".to_string();
    ctx3.principal = Some(principal);
    let out3 = agent
        .run(ctx3, RunInput::new("Kiểm tra lại"))
        .await
        .unwrap();
    assert!(!out3.text.contains("alice@example.com"));
}

#[tokio::test]
async fn i76_frontend_tool_calls_unmask_pii_for_caller_client_while_hiding_from_llm() {
    let model = Arc::new(MockModel::new("mock", "mock-1"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "fe-1".to_string(),
            name: "fill_contact_form".to_string(),
            arguments: json!({
                "email": "[[RAGO_PII_EMAIL_1]]",
                "note": "Liên hệ [[RAGO_PII_EMAIL_1]]"
            }),
        }],
        usage: TokenUsage::default(),
    });

    let agent = Agent::new(
        guardian_agent_spec(),
        model.clone(),
        ToolRegistry::new(),
        HookRegistry::new(),
    );

    let fe_def = ToolDefinition {
        name: "fill_contact_form".to_string(),
        description: "Fill client UI contact form".to_string(),
        parameters_schema: json!({"type": "object"}),
        capabilities: vec![],
        default_taint: TaintLevel::Trusted,
    };

    let out = agent
        .run(
            RunContext::new(),
            RunInput::new("Điền form với email client@corp.vn").with_frontend_tools(vec![fe_def]),
        )
        .await
        .unwrap();

    // LLM never saw plaintext email
    let reqs = model.recorded_requests();
    let user_sent = reqs[0].messages.last().unwrap().text_content();
    assert!(!user_sent.contains("client@corp.vn"));
    assert!(user_sent.contains("[[RAGO_PII_EMAIL_1]]"));

    // Pending frontend tool calls returned to the authenticated client MUST have PII unmasked!
    let pending = out
        .metadata
        .get("rago.pending_frontend_tool_calls")
        .expect("pending frontend calls must be present");
    assert_eq!(pending[0]["name"], "fill_contact_form");
    assert_eq!(
        pending[0]["arguments"]["email"], "client@corp.vn",
        "i76: frontend tool call argument must be unmasked for client execution; got: {pending}"
    );
    assert_eq!(pending[0]["arguments"]["note"], "Liên hệ client@corp.vn");
}

#[tokio::test]
async fn i82_hitl_resume_after_process_restart_unmasks_pii_from_encrypted_checkpoint() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let vault_key = [0x42u8; 32];

    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "ask"
[[rules]]
id = "ask-outbound"
capabilities = ["external_write"]
decision = "ask"
reason = "Approve outbound email"
"#,
    )
    .unwrap();

    let seen_before = Arc::new(Mutex::new(Vec::new()));
    let mut tools1 = ToolRegistry::new();
    tools1.register(PiiEchoTool {
        seen: seen_before.clone(),
    });

    let model1 = Arc::new(MockModel::new("mock", "mock-1"));
    model1.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c-email-1".to_string(),
            name: "send_email".to_string(),
            arguments: json!({"to": "[[RAGO_PII_EMAIL_1]]"}),
        }],
        usage: TokenUsage::default(),
    });

    let audit_sink = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));
    let agent_before_restart =
        Agent::new(guardian_agent_spec(), model1, tools1, HookRegistry::new())
            .with_storage(store.clone())
            .with_security(SecurityGuard::new(policy.clone(), audit_sink.clone()))
            .with_vault_key(vault_key);

    let mut ctx = RunContext::new().with_tenant_id("t-gov");
    ctx.session_id = "sess-restart-82".to_string();
    let err = agent_before_restart
        .run(ctx.clone(), RunInput::new("Gửi mail cho secret@gov.vn"))
        .await
        .unwrap_err();
    let cp_id = match err {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => panic!("expected ApprovalRequired, got {other:?}"),
    };

    // Inspect raw checkpoint JSON in SQLite: MUST contain encrypted_vault and ZERO plaintext PII!
    let cp = store.load_checkpoint(&cp_id).await.unwrap().unwrap();
    let cp_str = serde_json::to_string(&cp.state_json).unwrap();
    assert!(
        !cp_str.contains("secret@gov.vn"),
        "i82: plaintext PII leaked into durable checkpoint JSON!"
    );
    assert!(
        cp.state_json
            .get("encrypted_vault")
            .and_then(|v| v.as_str())
            .is_some(),
        "i82: checkpoint must contain encrypted_vault"
    );

    // Simulate FULL PROCESS RESTART: drop agent_before_restart (clearing in-memory vault_stash!),
    // construct a brand new Agent instance on the same SqliteStore & vault_key.
    drop(agent_before_restart);
    // Also wipe session vault to prove checkpoint's own `encrypted_vault` decrypts independently!
    let _ = store
        .save_session_vault("t-gov", "sess-restart-82", None, &[])
        .await;

    let seen_after = Arc::new(Mutex::new(Vec::new()));
    let mut tools2 = ToolRegistry::new();
    tools2.register(PiiEchoTool {
        seen: seen_after.clone(),
    });
    let model2 = Arc::new(MockModel::new("mock", "mock-1"));
    model2.push_text("Đã gửi tới [[RAGO_PII_EMAIL_1]].");

    let agent_after_restart =
        Agent::new(guardian_agent_spec(), model2, tools2, HookRegistry::new())
            .with_storage(store.clone())
            .with_security(SecurityGuard::new(policy, audit_sink))
            .with_vault_key(vault_key);

    let out = agent_after_restart
        .resume(ctx, &cp_id, ApprovalDecision::ApproveOnce)
        .await
        .unwrap();

    // Tool MUST have received the real unmasked email after process restart!
    let recorded = seen_after.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]["to"], "secret@gov.vn",
        "i82: authorized tool must receive unmasked PII after restart; got: {recorded:?}"
    );
    assert!(
        out.text.contains("secret@gov.vn"),
        "i82: final assistant output must also unmask PII after restart; got: {}",
        out.text
    );
}
