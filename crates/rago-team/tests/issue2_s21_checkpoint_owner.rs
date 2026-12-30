#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, Member, MockModel, ModelResponse,
    NoOpAuditExporter, Principal, RagoError, RunContext, RunEvent, RunInput, TaintLevel,
    TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use rago_team::{HandoffSignal, SwarmRunner, Team, TeamMode};
use serde_json::json;

struct SensitiveWriteTool {
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for SensitiveWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_secret".to_string(),
            description: "Writes sensitive config".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::WriteFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("written"))
    }
}

fn make_hitl_agent(
    id: &str,
    model: Arc<MockModel>,
    hits: Arc<AtomicUsize>,
    storage: Arc<SqliteStore>,
) -> Arc<Agent> {
    let mut tools = ToolRegistry::new();
    tools.register(SensitiveWriteTool { hits });
    let gate = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-write-secret"
decision = "ask"
tools = ["write_secret"]
capabilities = ["write_fs"]
"#,
    )
    .unwrap();
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Run tool."
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#
    ))
    .unwrap();
    Arc::new(
        Agent::new(spec, model, tools, HookRegistry::new())
            .with_security(SecurityGuard::new(
                gate,
                AuditSink::new(None, Arc::new(NoOpAuditExporter)),
            ))
            .with_storage(storage),
    )
}

fn ctx_for(tenant: &str, subject: &str) -> RunContext {
    let mut ctx = RunContext::new().with_tenant_id(tenant);
    ctx.principal = Some(Principal {
        subject_id: subject.to_string(),
        tenant_id: tenant.to_string(),
        roles: vec!["viewer".to_string()],
        department_ids: Vec::new(),
        clearance_level: DataClassification::Level1Public,
    });
    ctx
}

#[tokio::test]
async fn s21a_team_and_swarm_verify_checkpoint_owner_before_consuming() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "tc1".to_string(),
            name: "write_secret".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model.push_text("Team approved done!");

    let worker = make_hitl_agent("worker", model, hits.clone(), storage.clone());
    let team = Team::new(
        "team-s21",
        "Team S21",
        TeamMode::Broadcast,
        vec![worker as Arc<dyn Member>],
    )
    .unwrap()
    .with_storage(storage.clone());

    let mut stream = team
        .run_stream(ctx_for("tenant-a", "alice"), RunInput::new("do work"))
        .await
        .unwrap();
    let mut cp_id = None;
    while let Some(evt) = stream.next().await {
        if let Ok(RunEvent::ApprovalRequired { checkpoint_id, .. }) = evt {
            cp_id = Some(checkpoint_id);
        }
    }
    let cp_id = cp_id.expect("Team must emit ApprovalRequired");

    let err = team
        .resume_with_approval(
            ctx_for("tenant-b", "mallory"),
            &cp_id,
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .expect_err("S21a: cross-tenant Team resume must be rejected");
    assert!(matches!(err, RagoError::PolicyDenied(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let out = team
        .resume_with_approval(
            ctx_for("tenant-a", "alice"),
            &cp_id,
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .expect("S21a: owner checkpoint must remain intact after rejected cross-tenant attempt");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(out.text.contains("Team approved done!"));

    // 2. SwarmRunner checkpoint ownership test (s21a)
    let swarm_hits = Arc::new(AtomicUsize::new(0));
    let swarm_model = Arc::new(MockModel::new("mock", "m"));
    swarm_model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "sc1".to_string(),
            name: "write_secret".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    swarm_model.push_text("Swarm approved done!");

    let swarm_agent = make_hitl_agent("entry", swarm_model, swarm_hits.clone(), storage.clone());
    let swarm = SwarmRunner::new(
        "swarm-s21",
        "Swarm S21",
        "entry",
        vec![swarm_agent as Arc<dyn Member>],
        HandoffSignal::new(),
    )
    .unwrap()
    .with_storage(storage);

    let mut s_stream = swarm
        .run_stream(ctx_for("tenant-a", "alice"), RunInput::new("do swarm"))
        .await
        .unwrap();
    let mut swarm_cp = None;
    while let Some(evt) = s_stream.next().await {
        if let Ok(RunEvent::ApprovalRequired { checkpoint_id, .. }) = evt {
            swarm_cp = Some(checkpoint_id);
        }
    }
    let swarm_cp = swarm_cp.expect("Swarm must emit ApprovalRequired");

    let s_err = swarm
        .resume_with_approval(
            ctx_for("tenant-b", "mallory"),
            &swarm_cp,
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .expect_err("S21a: cross-tenant Swarm resume must be rejected");
    assert!(matches!(s_err, RagoError::PolicyDenied(_)));
    assert_eq!(swarm_hits.load(Ordering::SeqCst), 0);

    let s_out = swarm
        .resume_with_approval(
            ctx_for("tenant-a", "alice"),
            &swarm_cp,
            ApprovalDecision::ApproveOnce,
            None,
        )
        .await
        .expect("S21a: owner Swarm checkpoint must remain intact after rejected attempt");
    assert_eq!(swarm_hits.load(Ordering::SeqCst), 1);
    assert!(s_out.text.contains("Swarm approved done!"));
}
