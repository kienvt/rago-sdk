#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rago_knowledge::KnowledgeEngine;
use rago_server::{AgentRegistry, AppState, build_router};
use rago_storage::InMemoryStore;
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn server_exposes_toc_hybrid_search_graph_query_and_openapi() {
    let storage = Arc::new(InMemoryStore::new());
    let engine = Arc::new(KnowledgeEngine::zero_model_in_memory());
    let registry = AgentRegistry::new(Arc::new(|_spec| {
        Err(rago_core::RagoError::InvalidSpec(
            "not used in kb api test".to_string(),
        ))
    }));
    let state = AppState::new(registry, storage).with_knowledge_engine(engine);
    let app = build_router(state);

    // 1. Ingest Law 134/2025/QH15 & Circular 05/2026/TT-BCA via POST /v1/knowledge/ingest
    for payload in [
        json!({
            "doc_id": "law-134",
            "title": "Luật Trí tuệ nhân tạo 134/2025/QH15",
            "content": "Chương I. Quy định chung\nĐiều 1. Phạm vi.\nChương II. Quản lý rủi ro\nĐiều 18. Báo cáo sự cố\nBáo cáo sự cố nghiêm trọng trong 72 giờ."
        }),
        json!({
            "doc_id": "tt-05",
            "title": "Thông tư 05/2026/TT-BCA",
            "content": "Điều 1. Sửa đổi, bổ sung Điều 18 Luật 134/2025/QH15 rút ngắn thời hạn báo cáo xuống 24 giờ."
        }),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/knowledge/ingest")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // 2. GET /v1/knowledge/docs/law-134/toc
    let toc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/knowledge/docs/law-134/toc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toc_resp.status(), StatusCode::OK);
    let toc_bytes = axum::body::to_bytes(toc_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let toc_json: Value = serde_json::from_slice(&toc_bytes).unwrap();
    assert_eq!(toc_json["canonical_code"], "134/2025/QH15");
    assert!(
        toc_json["compact_toc"]
            .as_str()
            .unwrap()
            .contains("Điều 18")
    );

    // 3. POST /v1/knowledge/search
    let search_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/search")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "query": "báo cáo sự cố 72 giờ", "top_k": 3 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_bytes = axum::body::to_bytes(search_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let search_json: Value = serde_json::from_slice(&search_bytes).unwrap();
    assert!(search_json["count"].as_u64().unwrap() >= 1);

    // 4. POST /v1/knowledge/graph/query (impact analysis)
    let graph_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/graph/query")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "mode": "impact", "query": "law-134", "max_hops": 2 }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_resp.status(), StatusCode::OK);
    let graph_bytes = axum::body::to_bytes(graph_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let graph_json: Value = serde_json::from_slice(&graph_bytes).unwrap();
    assert!(
        graph_json["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["relation"] == "AMENDS")
    );

    // 5. Verify OpenAPI document lists all 3 new paths
    let oas_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oas_resp.status(), StatusCode::OK);
    let oas_bytes = axum::body::to_bytes(oas_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let oas_str = String::from_utf8(oas_bytes.to_vec()).unwrap();
    assert!(oas_str.contains("/v1/knowledge/docs/{id}/toc"));
    assert!(oas_str.contains("/v1/knowledge/search"));
    assert!(oas_str.contains("/v1/knowledge/graph/query"));
}
