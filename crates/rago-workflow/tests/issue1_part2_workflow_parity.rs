#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, ModelResponse, RagoError, RunContext, TaintLevel,
    Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput, WorkflowSpec,
};
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::InMemoryStore;
use rago_workflow::{Step, StepPolicy, Workflow, WorkflowFactory, WorkflowState};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct ParallelData {
    a_val: Option<String>,
    b_val: Option<String>,
    c_val: Option<String>,
}

struct WriteTool(Arc<AtomicUsize>);

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write_doc".to_string(),
            description: "write".to_string(),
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
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("DONE"))
    }
}

fn make_agent(id: &str, model: Arc<MockModel>, tools: ToolRegistry) -> Agent {
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Work"
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: false
"#
    ))
    .unwrap();
    Agent::new(spec, model, tools, HookRegistry::default())
}

#[tokio::test]
async fn issue31_workflow_pauses_on_child_hitl_and_resumes_to_next_step() {
    let storage = Arc::new(InMemoryStore::new());
    let tool_hits = Arc::new(AtomicUsize::new(0));

    let m1 = Arc::new(MockModel::new("mock", "m1"));
    m1.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "write_doc".to_string(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    m1.push_text("Step 1 approved result");

    let mut tools = ToolRegistry::new();
    tools.register(WriteTool(Arc::clone(&tool_hits)));
    let a1: Arc<dyn Member> = Arc::new(
        make_agent("a1", m1, tools)
            .with_security(SecurityGuard::new(
                PolicyGate::ask_all(),
                AuditSink::default(),
            ))
            .with_storage(storage.clone()),
    );

    let m2 = Arc::new(MockModel::new("mock", "m2"));
    m2.push_text("Step 2 final result");
    let a2: Arc<dyn Member> = Arc::new(make_agent("a2", m2, ToolRegistry::new()));

    let wf = Workflow::try_new(
        "hitl_wf",
        "HITL WF",
        Step::Sequence {
            id: "root".to_string(),
            steps: vec![
                Step::Agent {
                    id: "step1".to_string(),
                    member: a1,
                    prompt: Arc::new(|_| "run step 1".to_string()),
                },
                Step::Agent {
                    id: "step2".to_string(),
                    member: a2,
                    prompt: Arc::new(|st| format!("after: {}", st.step_outputs["step1"])),
                },
            ],
        },
    )
    .unwrap()
    .with_storage(storage);

    let ctx = RunContext::new();
    let paused_state = wf.run(&ctx, json!({})).await.unwrap();
    assert!(paused_state.paused_step.is_some());
    assert_eq!(tool_hits.load(Ordering::SeqCst), 0);

    let cp_id = wf.checkpoint_id_for_run(&ctx.run_id);
    let final_state = wf
        .resume_with_approval(&cp_id, "approve_once", None, &ctx)
        .await
        .unwrap();
    assert!(final_state.paused_step.is_none());
    assert_eq!(tool_hits.load(Ordering::SeqCst), 1);
    assert_eq!(final_state.step_outputs["step1"], "Step 1 approved result");
    assert_eq!(final_state.step_outputs["step2"], "Step 2 final result");
}

#[tokio::test]
async fn issue32_and_40_parallel_checkpoint_preserves_succeeded_branches_and_data_mutations() {
    let storage = Arc::new(InMemoryStore::new());
    let a_runs = Arc::new(AtomicUsize::new(0));
    let b_runs = Arc::new(AtomicUsize::new(0));
    let c_runs = Arc::new(AtomicUsize::new(0));
    let fail_b = Arc::new(AtomicBool::new(true));

    let a_cnt = Arc::clone(&a_runs);
    let branch_a = Step::Fn {
        id: "branch_a".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ParallelData>| {
            let c = Arc::clone(&a_cnt);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                st.data.a_val = Some("from_a".to_string());
                st.step_outputs.insert("a".to_string(), "ok_a".to_string());
                Ok(st)
            })
        }),
    };

    let b_cnt = Arc::clone(&b_runs);
    let fb = Arc::clone(&fail_b);
    let branch_b = Step::Fn {
        id: "branch_b".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ParallelData>| {
            let c = Arc::clone(&b_cnt);
            let f = Arc::clone(&fb);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                if f.swap(false, Ordering::SeqCst) {
                    return Err(RagoError::Internal(
                        "branch B transient failure".to_string(),
                    ));
                }
                st.data.b_val = Some("from_b".to_string());
                st.step_outputs.insert("b".to_string(), "ok_b".to_string());
                Ok(st)
            })
        }),
    };

    let c_cnt = Arc::clone(&c_runs);
    let branch_c = Step::Fn {
        id: "branch_c".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ParallelData>| {
            let c = Arc::clone(&c_cnt);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                st.data.c_val = Some("from_c".to_string());
                st.step_outputs.insert("c".to_string(), "ok_c".to_string());
                Ok(st)
            })
        }),
    };

    let wf = Workflow::try_new(
        "par_wf",
        "Parallel WF",
        Step::Parallel {
            id: "fanout".to_string(),
            steps: vec![branch_a, branch_b, branch_c],
        },
    )
    .unwrap()
    .with_storage(storage);

    let ctx = RunContext::new();
    // Run 1: branch_b fails, branch_a and branch_c succeed and are persisted!
    assert!(wf.run(&ctx, ParallelData::default()).await.is_err());
    assert_eq!(a_runs.load(Ordering::SeqCst), 1);
    assert_eq!(b_runs.load(Ordering::SeqCst), 1);
    assert_eq!(c_runs.load(Ordering::SeqCst), 1);

    // Resume: ONLY branch_b runs again! branch_a & branch_c MUST NOT re-execute!
    let cp_id = wf.checkpoint_id_for_run(&ctx.run_id);
    let resumed = wf.resume(&cp_id, &ctx).await.unwrap();
    assert_eq!(
        a_runs.load(Ordering::SeqCst),
        1,
        "#32: branch_a must NOT re-run"
    );
    assert_eq!(
        b_runs.load(Ordering::SeqCst),
        2,
        "#32: branch_b should run on resume"
    );
    assert_eq!(
        c_runs.load(Ordering::SeqCst),
        1,
        "#32: branch_c must NOT re-run"
    );

    // #40: Step::Parallel preserves all 3 branch `data` mutations!
    assert_eq!(resumed.data.a_val.as_deref(), Some("from_a"));
    assert_eq!(resumed.data.b_val.as_deref(), Some("from_b"));
    assert_eq!(resumed.data.c_val.as_deref(), Some("from_c"));
}

#[tokio::test]
async fn issue38_39_41_duplicate_id_rejected_step_timeout_retry_yaml_condition_and_loop_scope() {
    // #39: Duplicate step IDs rejected at build time
    let dup = Workflow::<serde_json::Value>::try_new(
        "dup",
        "Dup",
        Step::Sequence {
            id: "root".to_string(),
            steps: vec![
                Step::Fn {
                    id: "same".to_string(),
                    func: Arc::new(|st| Box::pin(async move { Ok(st) })),
                },
                Step::Fn {
                    id: "same".to_string(),
                    func: Arc::new(|st| Box::pin(async move { Ok(st) })),
                },
            ],
        },
    );
    assert!(matches!(dup, Err(RagoError::InvalidSpec(_))));

    // #38: Step timeout & retry
    let attempts = Arc::new(AtomicUsize::new(0));
    let att = Arc::clone(&attempts);
    let wf_retry = Workflow::try_new(
        "retry_wf",
        "Retry WF",
        Step::Fn {
            id: "flaky".to_string(),
            func: Arc::new(move |st: WorkflowState<serde_json::Value>| {
                let c = Arc::clone(&att);
                Box::pin(async move {
                    if c.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(RagoError::Internal("boom".to_string()));
                    }
                    Ok(st)
                })
            }),
        },
    )
    .unwrap()
    .with_step_policy(
        "flaky",
        StepPolicy {
            timeout: Some(Duration::from_secs(2)),
            max_retries: 1,
            backoff_ms: 1,
        },
    );
    wf_retry.run(&RunContext::new(), json!({})).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // #41: YAML Condition + Loop `until_contains` ignores prior step output ("DONE")!
    let m_prior = Arc::new(MockModel::new("mock", "p"));
    m_prior.push_text("PRIOR_STEP_SAYS_DONE");
    let m_loop = Arc::new(MockModel::new("mock", "l"));
    m_loop.push_text("iteration 1 DONE");
    let m_then = Arc::new(MockModel::new("mock", "t"));
    m_then.push_text("BRANCH_TAKEN");

    let mut members: HashMap<String, Arc<dyn Member>> = HashMap::new();
    members.insert(
        "p".to_string(),
        Arc::new(make_agent("p", m_prior, ToolRegistry::new())),
    );
    members.insert(
        "l".to_string(),
        Arc::new(make_agent("l", m_loop.clone(), ToolRegistry::new())),
    );
    members.insert(
        "t".to_string(),
        Arc::new(make_agent("t", m_then, ToolRegistry::new())),
    );

    let spec = WorkflowSpec {
        id: "yaml_cond_loop".to_string(),
        name: "YAML Cond Loop".to_string(),
        definition: json!({
            "type": "sequence",
            "id": "root",
            "steps": [
                { "type": "agent", "id": "prior", "member_id": "p", "prompt": "start" },
                {
                    "type": "loop",
                    "id": "refine",
                    "max_iters": 3,
                    "until_contains": "DONE",
                    "body": { "type": "agent", "id": "worker", "member_id": "l", "prompt": "work" }
                },
                {
                    "type": "condition",
                    "id": "branch",
                    "step_id": "worker",
                    "contains": "DONE",
                    "then_branch": { "type": "agent", "id": "approved", "member_id": "t", "prompt": "ok" }
                }
            ]
        }),
    };

    let wf = WorkflowFactory::from_spec(&spec, &members).unwrap();
    let out = wf.run(&RunContext::new(), json!({})).await.unwrap();
    assert_eq!(
        m_loop.recorded_requests().len(),
        1,
        "#41: loop must NOT exit before running due to prior step containing 'DONE'!"
    );
    assert_eq!(
        out.step_outputs.get("approved").map(String::as_str),
        Some("BRANCH_TAKEN")
    );
}
