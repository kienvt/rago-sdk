#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rago_agent::{AgentFactory, ToolRegistry};
use rago_core::{
    HookRegistry, Member, MockModel, ProviderErrorCode, RagoError, RunContext, WorkflowSpec,
};
use rago_provider::ProviderRegistry;
use rago_storage::SqliteStore;
use rago_workflow::{Step, Workflow, WorkflowFactory, WorkflowState};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct ReviewState {
    score: u32,
    approved: bool,
    notes: Vec<String>,
}

fn mock_agent(id: &str, mock: Arc<MockModel>) -> Arc<dyn Member> {
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let yaml = format!(
        "id: {id}\nname: Agent {id}\ninstructions: Work.\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\n"
    );
    Arc::new(
        AgentFactory::from_yaml_str(&yaml, &providers, ToolRegistry::new(), HookRegistry::new())
            .unwrap(),
    )
}

#[tokio::test]
async fn workflow_sequence_parallel_condition_and_loop_execute_deterministically() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_parallel_seen = Arc::new(AtomicUsize::new(0));

    let a1 = Arc::clone(&active);
    let m1 = Arc::clone(&max_parallel_seen);
    let branch_a = Step::Fn {
        id: "branch_a".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ReviewState>| {
            let a = Arc::clone(&a1);
            let m = Arc::clone(&m1);
            Box::pin(async move {
                let n = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                a.fetch_sub(1, Ordering::SeqCst);
                st.step_outputs.insert("a".to_string(), "ok_a".to_string());
                Ok(st)
            })
        }),
    };

    let a2 = Arc::clone(&active);
    let m2 = Arc::clone(&max_parallel_seen);
    let branch_b = Step::Fn {
        id: "branch_b".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ReviewState>| {
            let a = Arc::clone(&a2);
            let m = Arc::clone(&m2);
            Box::pin(async move {
                let n = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                a.fetch_sub(1, Ordering::SeqCst);
                st.step_outputs.insert("b".to_string(), "ok_b".to_string());
                Ok(st)
            })
        }),
    };

    // Loop increments score until score >= 3
    let refine_loop = Step::Loop {
        id: "refine".to_string(),
        max_iters: 10,
        until: Arc::new(|st: &WorkflowState<ReviewState>| st.data.score >= 3),
        body: Box::new(Step::Fn {
            id: "inc".to_string(),
            func: Arc::new(|mut st: WorkflowState<ReviewState>| {
                Box::pin(async move {
                    st.data.score += 1;
                    st.data.notes.push(format!("pass-{}", st.data.score));
                    Ok(st)
                })
            }),
        }),
    };

    // Condition approves when score >= 3
    let decide = Step::Condition {
        id: "decide".to_string(),
        predicate: Arc::new(|st: &WorkflowState<ReviewState>| st.data.score >= 3),
        then_branch: Box::new(Step::Fn {
            id: "approve".to_string(),
            func: Arc::new(|mut st: WorkflowState<ReviewState>| {
                Box::pin(async move {
                    st.data.approved = true;
                    Ok(st)
                })
            }),
        }),
        else_branch: None,
    };

    let wf = Workflow::new(
        "full-wf",
        "Full Pipeline",
        Step::Sequence {
            id: "root".to_string(),
            steps: vec![
                Step::Parallel {
                    id: "fanout".to_string(),
                    steps: vec![branch_a, branch_b],
                },
                refine_loop,
                decide,
            ],
        },
    );

    let out = wf
        .run(&RunContext::new(), ReviewState::default())
        .await
        .unwrap();
    assert!(max_parallel_seen.load(Ordering::SeqCst) >= 2);
    assert_eq!(out.step_outputs.get("a").map(String::as_str), Some("ok_a"));
    assert_eq!(out.step_outputs.get("b").map(String::as_str), Some("ok_b"));
    assert_eq!(out.data.score, 3);
    assert!(out.data.approved);
    assert_eq!(out.data.notes, vec!["pass-1", "pass-2", "pass-3"]);
}

#[tokio::test]
async fn workflow_resumes_from_sqlite_checkpoint_without_reexecuting_completed_step() {
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let step1_calls = Arc::new(AtomicUsize::new(0));
    let step2_calls = Arc::new(AtomicUsize::new(0));

    let s1_counter = Arc::clone(&step1_calls);
    let step1 = Step::Fn {
        id: "step_1".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ReviewState>| {
            let c = Arc::clone(&s1_counter);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                st.data.notes.push("step1_done".to_string());
                Ok(st)
            })
        }),
    };

    let s2_counter = Arc::clone(&step2_calls);
    let step2 = Step::Fn {
        id: "step_2_flaky".to_string(),
        func: Arc::new(move |mut st: WorkflowState<ReviewState>| {
            let c = Arc::clone(&s2_counter);
            Box::pin(async move {
                let attempt = c.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    return Err(RagoError::provider(
                        ProviderErrorCode::Timeout,
                        "simulated transient network error",
                    ));
                }
                st.data.notes.push("step2_recovered".to_string());
                st.data.approved = true;
                Ok(st)
            })
        }),
    };

    let wf = Workflow::new(
        "resumable-wf",
        "Resumable Workflow",
        Step::Sequence {
            id: "seq".to_string(),
            steps: vec![step1, step2],
        },
    )
    .with_storage(store);

    let ctx = RunContext::new();
    // Run 1: step_1 succeeds and saves checkpoint -> step_2 fails with transient timeout
    let err = wf.run(&ctx, ReviewState::default()).await.unwrap_err();
    assert!(matches!(err, RagoError::Provider { .. }));
    assert_eq!(step1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(step2_calls.load(Ordering::SeqCst), 1);

    // Resume from saved SQLite checkpoint: step_1 MUST NOT re-execute!
    let cp_id = wf.checkpoint_id_for_run(&ctx.run_id);
    let resumed = wf.resume(&cp_id, &ctx).await.unwrap();
    assert_eq!(
        step1_calls.load(Ordering::SeqCst),
        1,
        "step_1 must NOT re-execute on checkpoint resume"
    );
    assert_eq!(step2_calls.load(Ordering::SeqCst), 2);
    assert!(resumed.data.approved);
    assert_eq!(resumed.data.notes, vec!["step1_done", "step2_recovered"]);
}

#[tokio::test]
async fn workflow_factory_builds_parallel_and_loop_pipeline_from_spec() {
    let m_draft = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_draft.push_text("Bản nháp v1");
    m_draft.push_text("Bản nháp FINAL_OK");

    let m_legal = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_legal.push_text("Pháp lý hợp lệ");
    let m_sec = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    m_sec.push_text("Bảo mật đạt chuẩn");

    let mut members: HashMap<String, Arc<dyn Member>> = HashMap::new();
    members.insert("drafter".to_string(), mock_agent("drafter", m_draft));
    members.insert("legal".to_string(), mock_agent("legal", m_legal));
    members.insert("sec".to_string(), mock_agent("sec", m_sec));

    let spec = WorkflowSpec {
        id: "spec-wf".to_string(),
        name: "Declarative Review Workflow".to_string(),
        definition: json!({
            "type": "sequence",
            "id": "main",
            "steps": [
                {
                    "type": "parallel",
                    "id": "checks",
                    "steps": [
                        { "type": "agent", "id": "legal_check", "member_id": "legal", "prompt": "Kiểm tra pháp lý" },
                        { "type": "agent", "id": "sec_check", "member_id": "sec", "prompt": "Kiểm tra bảo mật" }
                    ]
                },
                {
                    "type": "loop",
                    "id": "polish_loop",
                    "max_iters": 4,
                    "until_contains": "FINAL_OK",
                    "body": {
                        "type": "agent",
                        "id": "draft",
                        "member_id": "drafter",
                        "prompt": "Hoàn thiện dựa trên {{legal_check}} và {{sec_check}}"
                    }
                }
            ]
        }),
    };

    let wf = WorkflowFactory::from_spec(&spec, &members).unwrap();
    let out = wf.run(&RunContext::new(), json!({})).await.unwrap();
    assert_eq!(
        out.step_outputs.get("legal_check").map(String::as_str),
        Some("Pháp lý hợp lệ")
    );
    assert_eq!(
        out.step_outputs.get("sec_check").map(String::as_str),
        Some("Bảo mật đạt chuẩn")
    );
    assert_eq!(
        out.step_outputs.get("draft").map(String::as_str),
        Some("Bản nháp FINAL_OK")
    );
}
