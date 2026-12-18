#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::stream::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, HookRegistry, Member, MockModel, RagoError, RunContext, RunEvent, Storage,
};
use rago_storage::SqliteStore;
use rago_workflow::{GraphState, GraphTarget, StateGraphBuilder, Step, Workflow, WorkflowState};
use serde::{Deserialize, Serialize};

fn make_agent(id: &str, name: &str, instructions: &str, model: Arc<MockModel>) -> Agent {
    let spec = AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{name}"
instructions: "{instructions}"
model:
  provider: mock
  model_id: mock-model
guardian:
  enabled: false
"#
    ))
    .unwrap();
    Agent::new(spec, model, ToolRegistry::new(), HookRegistry::default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ReleasePipelineState {
    code: String,
    test_attempts: usize,
    tests_passed: bool,
    deployed: bool,
    escalated: bool,
}

/// Use Case 1: Cyclic Code -> Test -> Fix -> Test -> Deploy StateGraph with real `Agent` nodes.
/// Verifies dynamic conditional routing loops back to `fix_code` on failure and advances to `deploy` on pass.
#[tokio::test]
async fn uc1_cyclic_code_test_fix_deploy_state_graph() {
    let coder_model = Arc::new(MockModel::new("mock", "coder"));
    coder_model.push_text("fn calc(a: i32) -> i32 { a + 0 } // bug");
    coder_model.push_text("fn calc(a: i32) -> i32 { a * 2 } // fixed");

    let coder: Arc<dyn Member> = Arc::new(make_agent(
        "coder",
        "Coder",
        "Write and fix Rust functions",
        coder_model,
    ));

    let graph = StateGraphBuilder::<ReleasePipelineState>::new(
        "ci_cd_graph",
        "Cyclic CI/CD Reflection Graph",
    )
    .add_member_node(
        "draft_code",
        Arc::clone(&coder),
        Arc::new(|_| "Write calc(a) that doubles input".to_string()),
        Some(Arc::new(|s, out| s.code = out.to_string())),
    )
    .add_fn_node(
        "run_tests",
        Arc::new(|mut gs: GraphState<ReleasePipelineState>| {
            Box::pin(async move {
                gs.data.test_attempts += 1;
                gs.data.tests_passed = gs.data.code.contains("a * 2");
                gs.node_outputs.insert(
                    "run_tests".to_string(),
                    if gs.data.tests_passed {
                        "PASS".to_string()
                    } else {
                        "FAIL: expected a * 2".to_string()
                    },
                );
                Ok(gs)
            })
        }),
    )
    .add_member_node(
        "fix_code",
        Arc::clone(&coder),
        Arc::new(|gs| {
            format!(
                "Tests failed ({}). Fix code:\n{}",
                gs.node_outputs
                    .get("run_tests")
                    .cloned()
                    .unwrap_or_default(),
                gs.data.code
            )
        }),
        Some(Arc::new(|s, out| s.code = out.to_string())),
    )
    .add_fn_node(
        "deploy",
        Arc::new(|mut gs: GraphState<ReleasePipelineState>| {
            Box::pin(async move {
                gs.data.deployed = true;
                gs.node_outputs
                    .insert("deploy".to_string(), "DEPLOYED_PROD".to_string());
                Ok(gs)
            })
        }),
    )
    .add_fn_node(
        "escalate",
        Arc::new(|mut gs: GraphState<ReleasePipelineState>| {
            Box::pin(async move {
                gs.data.escalated = true;
                Ok(gs)
            })
        }),
    )
    .set_entry_point("draft_code")
    .add_edge("draft_code", "run_tests")
    .add_conditional_edges(
        "run_tests",
        Arc::new(|gs| {
            if gs.data.tests_passed {
                GraphTarget::node("deploy")
            } else if gs.data.test_attempts < 3 {
                GraphTarget::node("fix_code")
            } else {
                GraphTarget::node("escalate")
            }
        }),
    )
    .add_edge("fix_code", "run_tests")
    .add_edge_to_end("deploy")
    .add_edge_to_end("escalate")
    .compile()
    .unwrap();

    let final_state = graph
        .run(&RunContext::new(), ReleasePipelineState::default())
        .await
        .unwrap();

    assert!(final_state.data.tests_passed);
    assert!(final_state.data.deployed);
    assert!(!final_state.data.escalated);
    assert_eq!(final_state.data.test_attempts, 2);
    let visited: Vec<&str> = final_state
        .trace
        .iter()
        .map(|t| t.node_id.as_str())
        .collect();
    assert_eq!(
        visited,
        vec!["draft_code", "run_tests", "fix_code", "run_tests", "deploy"]
    );
    // 2 MockModel calls * 22 tokens = 44 total tokens accumulated.
    assert_eq!(final_state.total_usage.total_tokens, 44);
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ApprovalState {
    document_id: String,
    risk_score: u32,
    decision: String,
}

/// Use Case 2: Crash Recovery & Deterministic Resume on `SqliteStore`.
/// Simulates a failure/cancel before the final node, restarts with a brand-new `CompiledGraph`,
/// resumes from SQLite checkpoint, and verifies completed nodes are NOT executed twice.
#[tokio::test]
async fn uc2_state_graph_crash_recovery_and_sqlite_resume() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let ingest_calls = Arc::new(AtomicUsize::new(0));
    let score_calls = Arc::new(AtomicUsize::new(0));
    let publish_calls = Arc::new(AtomicUsize::new(0));

    let make_graph = |fail_publish: bool,
                      ic: Arc<AtomicUsize>,
                      sc: Arc<AtomicUsize>,
                      pc: Arc<AtomicUsize>,
                      st: Arc<dyn Storage>| {
        StateGraphBuilder::<ApprovalState>::new("doc_approval", "Document Approval")
            .with_storage(st)
            .add_fn_node(
                "ingest",
                Arc::new(move |mut gs: GraphState<ApprovalState>| {
                    let c = Arc::clone(&ic);
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        gs.data.document_id = "CV-2026-88".to_string();
                        Ok(gs)
                    })
                }),
            )
            .add_fn_node(
                "risk_score",
                Arc::new(move |mut gs: GraphState<ApprovalState>| {
                    let c = Arc::clone(&sc);
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        gs.data.risk_score = 15;
                        Ok(gs)
                    })
                }),
            )
            .add_fn_node(
                "publish",
                Arc::new(move |mut gs: GraphState<ApprovalState>| {
                    let c = Arc::clone(&pc);
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        if fail_publish {
                            return Err(RagoError::Internal("simulated power outage".to_string()));
                        }
                        gs.data.decision = "PUBLISHED".to_string();
                        Ok(gs)
                    })
                }),
            )
            .set_entry_point("ingest")
            .add_edge("ingest", "risk_score")
            .add_edge("risk_score", "publish")
            .add_edge_to_end("publish")
            .compile()
            .unwrap()
    };

    let ctx = RunContext::new();
    let g1 = make_graph(
        true,
        Arc::clone(&ingest_calls),
        Arc::clone(&score_calls),
        Arc::clone(&publish_calls),
        Arc::clone(&store) as Arc<dyn Storage>,
    );
    let err = g1.run(&ctx, ApprovalState::default()).await.unwrap_err();
    assert!(matches!(err, RagoError::Internal(_)));
    assert_eq!(ingest_calls.load(Ordering::SeqCst), 1);
    assert_eq!(score_calls.load(Ordering::SeqCst), 1);
    assert_eq!(publish_calls.load(Ordering::SeqCst), 1);

    // Simulated process restart: fresh graph instance resumes from SQLite checkpoint.
    let cp_id = g1.checkpoint_id_for_run(&ctx.run_id);
    let g2 = make_graph(
        false,
        Arc::clone(&ingest_calls),
        Arc::clone(&score_calls),
        Arc::clone(&publish_calls),
        Arc::clone(&store) as Arc<dyn Storage>,
    );
    let resumed = g2.resume(&cp_id, &ctx).await.unwrap();

    assert_eq!(resumed.data.document_id, "CV-2026-88");
    assert_eq!(resumed.data.decision, "PUBLISHED");
    // Ingest and risk_score were NOT re-run; only publish ran on resume!
    assert_eq!(ingest_calls.load(Ordering::SeqCst), 1);
    assert_eq!(score_calls.load(Ordering::SeqCst), 1);
    assert_eq!(publish_calls.load(Ordering::SeqCst), 2);
}

/// Use Case 3: LangGraph-Style Time-Travel State Forking on `SqliteStore`.
/// Original run routes to `reject` because `risk_score = 92`. Human operator forks from the
/// original checkpoint, overrides `risk_score = 10` and redirects `next_node = Some("route_decision")`
/// under a new run context, reaching `approve` while keeping the original checkpoint untouched.
#[tokio::test]
async fn uc3_time_travel_state_forking_preserves_original_checkpoint() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());

    let graph = StateGraphBuilder::<ApprovalState>::new("compliance_gate", "Compliance Gate")
        .with_storage(Arc::clone(&store) as Arc<dyn Storage>)
        .add_fn_node(
            "assess",
            Arc::new(|mut gs: GraphState<ApprovalState>| {
                Box::pin(async move {
                    if gs.data.risk_score == 0 {
                        gs.data.risk_score = 92;
                    }
                    Ok(gs)
                })
            }),
        )
        .add_fn_node(
            "route_decision",
            Arc::new(|gs: GraphState<ApprovalState>| Box::pin(async move { Ok(gs) })),
        )
        .add_fn_node(
            "approve",
            Arc::new(|mut gs: GraphState<ApprovalState>| {
                Box::pin(async move {
                    gs.data.decision = "APPROVED".to_string();
                    Ok(gs)
                })
            }),
        )
        .add_fn_node(
            "reject",
            Arc::new(|mut gs: GraphState<ApprovalState>| {
                Box::pin(async move {
                    gs.data.decision = "REJECTED".to_string();
                    Ok(gs)
                })
            }),
        )
        .set_entry_point("assess")
        .add_edge("assess", "route_decision")
        .add_conditional_edges(
            "route_decision",
            Arc::new(|gs| {
                if gs.data.risk_score <= 30 {
                    GraphTarget::node("approve")
                } else {
                    GraphTarget::node("reject")
                }
            }),
        )
        .add_edge_to_end("approve")
        .add_edge_to_end("reject")
        .compile()
        .unwrap();

    let orig_ctx = RunContext::new();
    let orig = graph
        .run(
            &orig_ctx,
            ApprovalState {
                document_id: "HD-99".to_string(),
                risk_score: 0,
                decision: String::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(orig.data.decision, "REJECTED");

    // Time-travel fork: human overrides risk_score = 10 and rewinds to `route_decision`!
    let orig_cp = graph.checkpoint_id_for_run(&orig_ctx.run_id);
    let fork_ctx = RunContext::new();
    let forked = graph
        .fork_from_checkpoint(&orig_cp, &fork_ctx, |state, next_node| {
            state.data.risk_score = 10;
            state.data.decision.clear();
            *next_node = Some("route_decision".to_string());
        })
        .await
        .unwrap();

    assert_eq!(forked.data.decision, "APPROVED");
    assert_eq!(forked.data.risk_score, 10);

    // Confirm original checkpoint in SQLite is still intact with REJECTED!
    let orig_saved = store.load_checkpoint(&orig_cp).await.unwrap().unwrap();
    let orig_json = orig_saved.state_json.to_string();
    assert!(orig_json.contains("REJECTED"));
}

/// Use Case 4: Infinite Cycle Guard (`max_steps`) & Compile-Time Topology Validation.
#[tokio::test]
async fn uc4_graph_blocks_infinite_cycles_and_invalid_topology() {
    // Missing entry point -> compile error.
    let bad = StateGraphBuilder::<()>::new("bad", "Bad").compile();
    assert!(matches!(bad, Err(RagoError::InvalidSpec(_))));

    // Dangling static edge -> compile error.
    let dangling = StateGraphBuilder::<()>::new("dangling", "Dangling")
        .add_fn_node("a", Arc::new(|s| Box::pin(async move { Ok(s) })))
        .set_entry_point("a")
        .add_edge("a", "nonexistent")
        .compile();
    assert!(matches!(dangling, Err(RagoError::InvalidSpec(_))));

    // Infinite A -> B -> A cycle -> halted cleanly at max_steps.
    let cyclic = StateGraphBuilder::<()>::new("loop", "Infinite Loop")
        .add_fn_node("a", Arc::new(|s| Box::pin(async move { Ok(s) })))
        .add_fn_node("b", Arc::new(|s| Box::pin(async move { Ok(s) })))
        .set_entry_point("a")
        .add_edge("a", "b")
        .add_edge("b", "a")
        .with_max_steps(5)
        .compile()
        .unwrap();

    let err = cyclic.run(&RunContext::new(), ()).await.unwrap_err();
    assert!(matches!(err, RagoError::BudgetExceeded(_)));
}

/// Use Case 5: `CompiledGraph::run_stream` forwards `SubAgentEvent`s and final graph metadata.
#[tokio::test]
async fn uc5_state_graph_streams_sub_agent_events() {
    let model = Arc::new(MockModel::new("mock", "analyst"));
    model.push_text("Risk looks acceptable.");
    let analyst: Arc<dyn Member> =
        Arc::new(make_agent("analyst", "Risk Analyst", "Analyze risk", model));

    let graph = StateGraphBuilder::<String>::new("stream_graph", "Stream Graph")
        .add_member_node(
            "analyze",
            analyst,
            Arc::new(|s| format!("Analyze: {}", s.data)),
            Some(Arc::new(|data, out| *data = out.to_string())),
        )
        .set_entry_point("analyze")
        .add_edge_to_end("analyze")
        .compile()
        .unwrap();

    let mut stream = graph
        .run_stream(RunContext::new(), "proposal v1".to_string())
        .await
        .unwrap();

    let mut saw_started = false;
    let mut saw_sub_event = false;
    let mut completed = None;
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::RunStarted { .. } => saw_started = true,
            RunEvent::SubAgentEvent { child_agent_id, .. } if child_agent_id == "analyst" => {
                saw_sub_event = true;
            }
            RunEvent::RunCompleted { output } => completed = Some(output),
            _ => {}
        }
    }

    assert!(saw_started);
    assert!(saw_sub_event);
    let out = completed.expect("must emit RunCompleted");
    assert!(out.text.contains("Risk looks acceptable"));
    assert_eq!(
        out.metadata["rago.graph.trace"],
        serde_json::json!(["analyze"])
    );
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ReleaseAssessment {
    security_ok: bool,
    cost_usd_estimate: u32,
    notes: Vec<String>,
}

/// Use Case 6: `Workflow::run_stream` + `Step::ParallelMerge` custom typed state reducer.
/// Both parallel branches mutate different fields of `ReleaseAssessment`; custom reducer merges
/// both mutations cleanly while streaming live `SubAgentEvent`s.
#[tokio::test]
async fn uc6_workflow_parallel_merge_reducer_and_live_streaming() {
    let reviewer_model = Arc::new(MockModel::new("mock", "sec"));
    reviewer_model.push_text("Security scan passed with 0 CVEs.");
    let sec_agent: Arc<dyn Member> = Arc::new(make_agent(
        "sec_bot",
        "Security Bot",
        "Check CVEs",
        reviewer_model,
    ));

    let root = Step::Sequence {
        id: "release_check".to_string(),
        steps: vec![
            Step::Agent {
                id: "sec_agent_step".to_string(),
                member: sec_agent,
                prompt: Arc::new(|_| "Scan release candidate".to_string()),
            },
            Step::ParallelMerge {
                id: "parallel_audits".to_string(),
                steps: vec![
                    Step::Fn {
                        id: "security_branch".to_string(),
                        func: Arc::new(|mut ws: WorkflowState<ReleaseAssessment>| {
                            Box::pin(async move {
                                ws.data.security_ok = true;
                                ws.data.notes.push("sec:clean".to_string());
                                Ok(ws)
                            })
                        }),
                    },
                    Step::Fn {
                        id: "cost_branch".to_string(),
                        func: Arc::new(|mut ws: WorkflowState<ReleaseAssessment>| {
                            Box::pin(async move {
                                ws.data.cost_usd_estimate = 420;
                                ws.data.notes.push("cost:within-budget".to_string());
                                Ok(ws)
                            })
                        }),
                    },
                ],
                merger: Arc::new(|_base, branches| ReleaseAssessment {
                    security_ok: branches.iter().any(|b| b.security_ok),
                    cost_usd_estimate: branches
                        .iter()
                        .map(|b| b.cost_usd_estimate)
                        .max()
                        .unwrap_or(0),
                    notes: branches.iter().flat_map(|b| b.notes.clone()).collect(),
                }),
            },
        ],
    };

    let wf = Workflow::new("release_wf", "Release Workflow", root);
    let mut stream = wf
        .run_stream(RunContext::new(), ReleaseAssessment::default())
        .await
        .unwrap();

    let mut sub_events = 0usize;
    let mut final_out = None;
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::SubAgentEvent { .. } => sub_events += 1,
            RunEvent::RunCompleted { output } => final_out = Some(output),
            _ => {}
        }
    }

    assert!(sub_events >= 1);
    let out = final_out.expect("workflow stream must emit RunCompleted");
    let merged: ReleaseAssessment =
        serde_json::from_value(out.metadata["rago.workflow.state"].clone()).unwrap();
    assert!(merged.security_ok);
    assert_eq!(merged.cost_usd_estimate, 420);
    assert_eq!(merged.notes, vec!["sec:clean", "cost:within-budget"]);
}
