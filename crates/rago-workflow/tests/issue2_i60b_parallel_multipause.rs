#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, ModelResponse, NoOpAuditExporter, RagoError,
    RunContext, TaintLevel, TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition,
    ToolOutput,
};
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use rago_workflow::{Step, Workflow};
use serde_json::json;

struct CountingTool {
    name: String,
    cap: ToolCapability,
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Counting tool".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![self.cap],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("ok:{}", self.name)))
    }
}

#[tokio::test]
async fn i60b_parallel_workflow_with_two_paused_branches_does_not_rerun_branch_b_tools() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let branch_a_write_hits = Arc::new(AtomicUsize::new(0));
    let branch_b_prep_hits = Arc::new(AtomicUsize::new(0));
    let branch_b_write_hits = Arc::new(AtomicUsize::new(0));

    let gate = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-writes"
decision = "ask"
capabilities = ["write_fs"]
"#,
    )
    .unwrap();

    // Branch A: calls write_a (pauses HITL), then finishes.
    let model_a = Arc::new(MockModel::new("mock", "m"));
    model_a.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "a1".to_string(),
            name: "write_a".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model_a.push_text("BRANCH_A_DONE");
    let mut tools_a = ToolRegistry::new();
    tools_a.register(CountingTool {
        name: "write_a".to_string(),
        cap: ToolCapability::WriteFs,
        hits: branch_a_write_hits.clone(),
    });
    let spec_a = AgentSpec::from_yaml_str(
        r#"
id: agent_a
name: "Agent A"
instructions: "A"
model: { provider: mock, model_id: m }
guardian: { enabled: false }
"#,
    )
    .unwrap();
    let agent_a = Arc::new(
        Agent::new(spec_a, model_a, tools_a, HookRegistry::new())
            .with_security(SecurityGuard::new(
                gate.clone(),
                AuditSink::new(None, Arc::new(NoOpAuditExporter)),
            ))
            .with_storage(storage.clone()),
    );

    // Branch B: calls an allowed `prep_b` tool FIRST (runs before pause!), then `write_b` (pauses HITL), then finishes.
    let model_b = Arc::new(MockModel::new("mock", "m"));
    model_b.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "b_prep".to_string(),
                name: "prep_b".to_string(),
                arguments: json!({}),
            },
            ToolCallRequest {
                call_id: "b_write".to_string(),
                name: "write_b".to_string(),
                arguments: json!({}),
            },
        ],
        usage: TokenUsage::default(),
    });
    model_b.push_text("BRANCH_B_DONE");
    let mut tools_b = ToolRegistry::new();
    tools_b.register(CountingTool {
        name: "prep_b".to_string(),
        cap: ToolCapability::ReadFs,
        hits: branch_b_prep_hits.clone(),
    });
    tools_b.register(CountingTool {
        name: "write_b".to_string(),
        cap: ToolCapability::WriteFs,
        hits: branch_b_write_hits.clone(),
    });
    let spec_b = AgentSpec::from_yaml_str(
        r#"
id: agent_b
name: "Agent B"
instructions: "B"
model: { provider: mock, model_id: m }
guardian: { enabled: false }
"#,
    )
    .unwrap();
    let agent_b = Arc::new(
        Agent::new(spec_b, model_b, tools_b, HookRegistry::new())
            .with_security(SecurityGuard::new(
                gate,
                AuditSink::new(None, Arc::new(NoOpAuditExporter)),
            ))
            .with_storage(storage.clone()),
    );

    let wf = Workflow::new(
        "wf-60b",
        "Parallel Multi-Pause",
        Step::Parallel {
            id: "par".to_string(),
            steps: vec![
                Step::Agent {
                    id: "step_a".to_string(),
                    member: agent_a as Arc<dyn Member>,
                    prompt: Arc::new(|_| "run A".to_string()),
                },
                Step::Agent {
                    id: "step_b".to_string(),
                    member: agent_b as Arc<dyn Member>,
                    prompt: Arc::new(|_| "run B".to_string()),
                },
            ],
        },
    )
    .with_storage(storage);

    let ctx = RunContext::new();
    let wf_cp = wf.checkpoint_id_for_run(&ctx.run_id);

    // Initial run: BOTH branches pause; branch B's `prep_b` ran ONCE!
    let st1 = wf.run(&ctx, json!({})).await.unwrap();
    assert!(st1.paused_step.is_some());
    assert_eq!(
        st1.pending_paused_steps.len(),
        1,
        "i60b: second paused parallel branch must be preserved in pending_paused_steps!"
    );
    assert_eq!(branch_b_prep_hits.load(Ordering::SeqCst), 1);

    // Approve first branch -> promotes second paused branch WITHOUT re-running branch B from scratch!
    let st2 = wf
        .resume_with_approval(&wf_cp, "approve_once", None, &ctx)
        .await
        .unwrap();
    assert!(
        st2.paused_step.is_some(),
        "i60b: workflow must pause for the second branch's existing checkpoint"
    );
    assert_eq!(
        branch_b_prep_hits.load(Ordering::SeqCst),
        1,
        "i60b: branch B's already-executed tool MUST NOT run a second time!"
    );

    // Approve second branch -> completes workflow with BOTH branch outputs!
    let st3 = wf
        .resume_with_approval(&wf_cp, "approve_once", None, &ctx)
        .await
        .unwrap();
    assert!(st3.paused_step.is_none());
    assert_eq!(branch_a_write_hits.load(Ordering::SeqCst), 1);
    assert_eq!(branch_b_prep_hits.load(Ordering::SeqCst), 1);
    assert_eq!(branch_b_write_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        st3.step_outputs.get("step_a").map(String::as_str),
        Some("BRANCH_A_DONE")
    );
    assert_eq!(
        st3.step_outputs.get("step_b").map(String::as_str),
        Some("BRANCH_B_DONE")
    );
}
