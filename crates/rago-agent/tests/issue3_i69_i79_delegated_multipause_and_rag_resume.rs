#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, KnowledgeRetriever, Member, MockModel,
    ModelResponse, NoOpAuditExporter, RagoError, RetrievedContext, RunContext, RunInput,
    TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{ApprovalDecision, AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;

struct DelegatedPauseTool {
    name: String,
    resumed_results: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for DelegatedPauseTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Simulates a delegated sub-agent that pauses for HITL".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": { "task": { "type": "string" } },
                "required": ["task"]
            }),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        let task = args["task"].as_str().unwrap_or("unknown");
        Err(RagoError::ApprovalRequired {
            checkpoint_id: format!("child_cp_{}_{}", self.name, task),
        })
    }

    async fn resume_approval(
        &self,
        _ctx: &RunContext,
        args: serde_json::Value,
        child_checkpoint_id: &str,
        decision: &str,
        _feedback: Option<String>,
    ) -> Result<ToolOutput, RagoError> {
        let task = args["task"].as_str().unwrap_or("unknown");
        let msg = format!("resumed:{}:{}:{}", task, child_checkpoint_id, decision);
        self.resumed_results.lock().unwrap().push(msg.clone());
        Ok(ToolOutput::ok(msg))
    }
}

#[tokio::test]
async fn i69_parallel_delegated_tools_pausing_simultaneously_all_resume_sequentially() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let resumed_log = Arc::new(Mutex::new(Vec::new()));

    let mut tools = ToolRegistry::new();
    tools.register(DelegatedPauseTool {
        name: "delegate_worker".to_string(),
        resumed_results: resumed_log.clone(),
    });

    let model = Arc::new(MockModel::new("mock", "m1"));
    // Turn 1: parent calls TWO delegated tools in parallel; BOTH return ApprovalRequired!
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "call_a".to_string(),
                name: "delegate_worker".to_string(),
                arguments: json!({"task": "alpha"}),
            },
            ToolCallRequest {
                call_id: "call_b".to_string(),
                name: "delegate_worker".to_string(),
                arguments: json!({"task": "beta"}),
            },
        ],
        usage: TokenUsage::default(),
    });
    // Turn 2: after BOTH children are approved, parent produces final answer.
    model.push_text("Combined alpha and beta successfully.");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: parent-69
name: "Parent 69"
instructions: "Coordinate parallel workers."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#,
    )
    .unwrap();

    let agent =
        Agent::new(spec, model.clone(), tools, HookRegistry::new()).with_storage(store.clone());

    let ctx = RunContext::new();
    let err1 = agent
        .run(ctx.clone(), RunInput::new("Run both workers"))
        .await
        .unwrap_err();
    let cp1 = match err1 {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => panic!("expected first ApprovalRequired, got {other:?}"),
    };

    // Resuming cp1 approves child alpha -> MUST pause again with cp2 for child beta!
    let err2 = agent
        .resume(ctx.clone(), &cp1, ApprovalDecision::ApproveOnce)
        .await
        .unwrap_err();
    let cp2 = match err2 {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => panic!("i69: expected second ApprovalRequired for sibling child, got {other:?}"),
    };
    assert_ne!(cp1, cp2);

    // Resuming cp2 approves child beta -> completes run with BOTH tool results sent to LLM!
    let out = agent
        .resume(ctx, &cp2, ApprovalDecision::ApproveOnce)
        .await
        .unwrap();
    assert!(out.text.contains("Combined alpha and beta"));

    let log = resumed_log.lock().unwrap().clone();
    assert_eq!(
        log.len(),
        2,
        "i69: both parallel delegated children must be resumed"
    );
    assert!(log.iter().any(|s| s.contains("alpha")));
    assert!(log.iter().any(|s| s.contains("beta")));

    // Verify the parent LLM received BOTH non-error ToolResult messages!
    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let tool_results: Vec<String> = reqs[1]
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|p| match p {
            rago_core::ContentPart::ToolResult {
                output,
                is_error: false,
                ..
            } => Some(output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert!(tool_results.iter().any(|t| t.contains("resumed:alpha")));
    assert!(tool_results.iter().any(|t| t.contains("resumed:beta")));
}

struct StaticRagRetriever;

#[async_trait]
impl KnowledgeRetriever for StaticRagRetriever {
    async fn retrieve(
        &self,
        _ctx: &RunContext,
        _query: &str,
    ) -> Result<Vec<RetrievedContext>, RagoError> {
        Ok(vec![RetrievedContext {
            source_id: "ND-79/2025".to_string(),
            title: Some("Nghị định 79".to_string()),
            content: "Quy định xử lý hồ sơ sau khi phê duyệt HITL.".to_string(),
            score: Some(0.99),
            data_classification: DataClassification::Level2Internal,
            metadata: Default::default(),
        }])
    }
}

struct SimpleWriteTool;

#[async_trait]
impl Tool for SimpleWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "save_record".to_string(),
            description: "Save record".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok("saved_ok"))
    }
}

#[tokio::test]
async fn i79_retrieved_rag_context_and_citations_survive_hitl_pause_and_resume() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-write"
capabilities = ["external_write"]
decision = "ask"
reason = "Confirm save"
"#,
    )
    .unwrap();
    let audit = AuditSink::new(Some(store.clone()), Arc::new(NoOpAuditExporter));

    let mut tools = ToolRegistry::new();
    tools.register(SimpleWriteTool);

    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "save_record".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model.push_text("Đã lưu theo [ND-79/2025].");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: rag-hitl-79
name: "RAG HITL 79"
instructions: "Always cite regulations."
model:
  provider: mock
  model_id: m1
guardian:
  enabled: false
"#,
    )
    .unwrap();

    let agent = Agent::new(spec, model.clone(), tools, HookRegistry::new())
        .with_storage(store)
        .with_security(SecurityGuard::new(policy, audit))
        .with_retriever(Arc::new(StaticRagRetriever));

    let ctx = RunContext::new();
    let err = agent
        .run(ctx.clone(), RunInput::new("Lưu hồ sơ theo Nghị định 79"))
        .await
        .unwrap_err();
    let cp_id = match err {
        RagoError::ApprovalRequired { checkpoint_id } => checkpoint_id,
        other => panic!("expected ApprovalRequired, got {other:?}"),
    };

    let out = agent
        .resume(ctx, &cp_id, ApprovalDecision::ApproveOnce)
        .await
        .unwrap();

    // 1. Resumed turn model request MUST still include the RAG context block in instructions!
    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let resumed_instr = reqs[1].instructions.as_deref().unwrap_or("");
    assert!(
        resumed_instr.contains("ND-79/2025")
            && resumed_instr.contains("Quy định xử lý hồ sơ sau khi phê duyệt HITL"),
        "i79: RAG retrieved_context_block was lost on HITL resume! instructions={resumed_instr}"
    );

    // 2. Final RunOutput.metadata MUST still include rago.retrieved_citations!
    let citations = out
        .metadata
        .get("rago.retrieved_citations")
        .and_then(|v| v.as_array())
        .expect("i79: rago.retrieved_citations must survive HITL resume");
    assert_eq!(citations.len(), 1);
    assert_eq!(citations[0]["source_id"], "ND-79/2025");
}
