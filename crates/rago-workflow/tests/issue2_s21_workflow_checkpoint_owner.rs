#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_core::{DataClassification, Principal, RagoError, RunContext};
use rago_storage::SqliteStore;
use rago_workflow::{GraphState, StateGraphBuilder, Step, Workflow, WorkflowState};
use serde_json::{Value, json};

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
async fn s21b_workflow_and_graph_workflow_block_cross_tenant_checkpoint_resume() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());

    // 1. Workflow::resume blocks tenant B from reading tenant A's step outputs.
    let wf = Workflow::new(
        "wf-s21",
        "WF S21",
        Step::Sequence {
            id: "seq".to_string(),
            steps: vec![Step::Fn {
                id: "secret_step".to_string(),
                func: Arc::new(|mut st: WorkflowState<Value>| {
                    Box::pin(async move {
                        st.step_outputs.insert(
                            "secret_step".to_string(),
                            "TENANT_A_PRIVATE_OUTPUT".to_string(),
                        );
                        st.data = json!({"secret": "alpha-only"});
                        Ok(st)
                    })
                }),
            }],
        },
    )
    .with_storage(storage.clone());

    let ctx_a = ctx_for("tenant-a", "alice");
    let cp_id = wf.checkpoint_id_for_run(&ctx_a.run_id);
    let st = wf.run(&ctx_a, json!({})).await.unwrap();
    assert_eq!(
        st.step_outputs.get("secret_step").map(String::as_str),
        Some("TENANT_A_PRIVATE_OUTPUT")
    );

    let err = wf
        .resume(&cp_id, &ctx_for("tenant-b", "mallory"))
        .await
        .expect_err("S21b: tenant B MUST NOT read/resume tenant A's workflow checkpoint");
    assert!(matches!(err, RagoError::PolicyDenied(_)));

    let ok = wf.resume(&cp_id, &ctx_a).await.unwrap();
    assert_eq!(ok.data["secret"], "alpha-only");

    // 2. CompiledGraph::resume & fork_from_checkpoint also block cross-tenant access.
    let g = StateGraphBuilder::<Value>::new("graph-s21", "Graph S21")
        .add_fn_node(
            "n1",
            Arc::new(|mut st: GraphState<Value>| {
                Box::pin(async move {
                    st.data = json!({"graph_secret": "tenant-a-only"});
                    Ok(st)
                })
            }),
        )
        .set_entry_point("n1")
        .add_edge_to_end("n1")
        .with_storage(storage)
        .compile()
        .unwrap();

    let g_ctx_a = ctx_for("tenant-a", "alice");
    let g_cp = g.checkpoint_id_for_run(&g_ctx_a.run_id);
    let _ = g.run(&g_ctx_a, json!({})).await.unwrap();

    let g_err = g
        .resume(&g_cp, &ctx_for("tenant-b", "mallory"))
        .await
        .expect_err("S21b: tenant B MUST NOT resume tenant A's CompiledGraph checkpoint");
    assert!(matches!(g_err, RagoError::PolicyDenied(_)));

    let fork_err = g
        .fork_from_checkpoint(&g_cp, &ctx_for("tenant-b", "mallory"), |_, _| {})
        .await
        .expect_err("S21b: tenant B MUST NOT fork tenant A's CompiledGraph checkpoint");
    assert!(matches!(fork_err, RagoError::PolicyDenied(_)));
}
