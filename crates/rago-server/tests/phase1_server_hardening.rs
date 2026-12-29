#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, KnowledgeQuery, MockModel, ModelSpec, RunContext,
};
use rago_knowledge::{InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder};
use rago_server::{AgentRegistry, AppState, build_router};
use rago_storage::SqliteStore;
use serde_json::json;
use tower::ServiceExt;

fn sample_spec(id: &str) -> AgentSpec {
    let mut spec = AgentSpec {
        id: id.to_string(),
        name: format!("Agent {id}"),
        brand_name: "Rago Platform".to_string(),
        instructions: "Bạn là trợ lý AI.".to_string(),
        model: ModelSpec {
            provider: "openai".to_string(),
            model_id: "mock-1".to_string(),
            base_url: None,
            api_key_env: None,
            temperature: None,
            max_output_tokens: None,
        },
        tools: vec![],
        mcp_servers: vec![],
        skills: vec![],
        policy_profile: None,
        budget: Default::default(),
        guardian: Default::default(),
        ai_risk_tier: rago_core::AiRiskTier::Low,
        data_classification: DataClassification::Level1Public,
        strict_grounded: false,
    };
    spec.guardian.enabled = false;
    spec
}

async fn body_to_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn server_cancel_session_history_knowledge_ingest_and_ttl_eviction() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let vectors = Arc::new(InMemoryVectorStore::new());
    let embedder = Arc::new(LocalHashEmbedder::default());
    let kb = Arc::new(KnowledgeBase::new(vectors, embedder));

    let mock = MockModel::new("openai", "mock-1");
    mock.push_text("Chào bạn, đã ghi nhận phiên làm việc!");
    mock.push_text("Phiên thứ hai trả lời xong.");
    mock.push_text("Phiên thứ ba để kiểm tra eviction.");

    let registry = AgentRegistry::with_fixed_model(
        Arc::new(mock),
        ToolRegistry::new(),
        HookRegistry::new(),
        None,
        Some(Arc::clone(&storage) as Arc<dyn rago_core::Storage>),
    );
    registry.upsert_spec(sample_spec("assistant")).unwrap();

    let state = AppState::new(
        registry,
        Arc::clone(&storage) as Arc<dyn rago_core::Storage>,
    )
    .with_knowledge_base(Arc::clone(&kb))
    .with_run_ttl(Duration::from_millis(10))
    .with_max_retained_runs(2);

    let app = build_router(state.clone());

    // 1. Create a run in session `sess-demo`
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "agent_id": "assistant",
                        "session_id": "sess-demo",
                        "message": "Xin chào từ HTTP API"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let run1 = body_to_json(resp).await;
    let run1_id = run1["run_id"].as_str().unwrap().to_string();

    // 2. GET /v1/sessions/sess-demo/messages -> returns persisted user + assistant turns
    let hist_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/sessions/sess-demo/messages?limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hist_resp.status(), StatusCode::OK);
    let hist = body_to_json(hist_resp).await;
    assert_eq!(hist["session_id"], "sess-demo");
    assert_eq!(hist["count"], 2);

    // 3. POST /v1/runs/{id}/cancel -> triggers cancellation cleanly
    let cancel_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run1_id}/cancel"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancel_json = body_to_json(cancel_resp).await;
    assert_eq!(cancel_json["status"], "cancelled");

    // 4. POST /v1/knowledge/ingest -> indexes Vietnamese document into KnowledgeBase
    let ingest_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/ingest")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "doc_id": "nd-142-2026",
                        "title": "Nghị định 142/2026",
                        "content": "Điều 18. Hệ thống trí tuệ nhân tạo rủi ro cao bắt buộc giám sát con người (HITL)."
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ingest_resp.status(), StatusCode::OK);
    let ingest_json = body_to_json(ingest_resp).await;
    assert!(ingest_json["chunks_indexed"].as_u64().unwrap() >= 1);

    let hits = kb
        .search(
            &RunContext::new(),
            &KnowledgeQuery {
                text: "giám sát con người HITL".to_string(),
                top_k: 3,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].doc_id, "nd-142-2026");

    // 5. TTL eviction cleans up expired completed runs
    tokio::time::sleep(Duration::from_millis(25)).await;
    let evicted = state.evict_expired_runs().await;
    assert_eq!(evicted, 1);
    assert_eq!(state.active_runs_count().await, 0);

    // 6. OpenAPI spec advertises all new endpoints
    let oapi_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oapi_resp.status(), StatusCode::OK);
    let oapi = body_to_json(oapi_resp).await;
    assert!(oapi["paths"]["/v1/runs/{id}/cancel"].is_object());
    assert!(oapi["paths"]["/v1/sessions/{id}/messages"].is_object());
    assert!(oapi["paths"]["/v1/knowledge/ingest"].is_object());
}
