#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rago_agent::{AgentFactory, ToolRegistry};
use rago_agui::{AgUiAdapter, AgUiMessage, RunAgentInput};
use rago_core::{AgentSpec, HookRegistry, MockModel};
use rago_provider::ProviderRegistry;
use rago_server::{AgentRegistry, AppState, build_router};
use rago_storage::InMemoryStore;
use serde_json::json;
use tower::ServiceExt;

fn build_mock_agent(id: &str, reply: &str) -> Arc<rago_agent::Agent> {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_text(reply);
    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);
    let yaml = format!(
        "id: {id}\nname: {id}\ninstructions: Test agent\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\n"
    );
    Arc::new(
        AgentFactory::from_yaml_str(&yaml, &providers, ToolRegistry::new(), HookRegistry::new())
            .unwrap(),
    )
}

#[tokio::test]
async fn dynamic_agui_endpoint_routes_without_fixed_url_agent_id_and_supports_custom_adapter() {
    // 1. Dynamic routing on `POST /v1/ag-ui` via `forwardedProps.agentId`
    let registry = AgentRegistry::new(Arc::new(|spec: &AgentSpec| {
        Ok(build_mock_agent(
            &spec.id,
            &format!("Reply from {}", spec.id),
        ))
    }));
    for id in ["legal-bot", "coder-bot"] {
        let yaml = format!(
            "id: {id}\nname: {id}\ninstructions: Helper\nmodel:\n  provider: openai\n  model_id: gpt-5-mini\n"
        );
        let spec: AgentSpec = serde_yaml_ng::from_str(&yaml).unwrap();
        registry.upsert_spec(spec).unwrap();
    }

    let state =
        AppState::new(registry, Arc::new(InMemoryStore::new())).with_default_agent_id("legal-bot");
    let app = build_router(state);

    // Call single endpoint `POST /v1/ag-ui` selecting `coder-bot` dynamically via forwardedProps!
    let input = RunAgentInput {
        thread_id: "thr_web_1".to_string(),
        run_id: "run_web_1".to_string(),
        state: json!({ "view": "editor" }),
        messages: vec![AgUiMessage::user("m1", "Kiểm tra code giúp tôi")],
        tools: vec![],
        context: vec![],
        forwarded_props: json!({ "agentId": "coder-bot" }),
        resume: None,
    };
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&input).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("RUN_STARTED"));
    assert!(body.contains("STATE_SNAPSHOT"));
    assert!(body.contains("Reply from coder-bot"));
    assert!(body.contains("RUN_FINISHED"));

    // 2. Open custom `AgUiAdapter::for_member(...)` mounted on AppState (completely decoupled from AgentRegistry!)
    let custom_agent = build_mock_agent("standalone", "Hello from Open AgUiAdapter!");
    let empty_registry = AgentRegistry::new(Arc::new(|_| {
        Err(rago_core::RagoError::InvalidSpec("unused".to_string()))
    }));
    let open_state = AppState::new(empty_registry, Arc::new(InMemoryStore::new()))
        .with_agui_adapter(Arc::new(AgUiAdapter::for_member(custom_agent)));
    let open_app = build_router(open_state);

    let open_resp = open_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/ag-ui")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_string(&RunAgentInput {
                        messages: vec![AgUiMessage::user("m2", "Xin chào")],
                        ..Default::default()
                    })
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_resp.status(), StatusCode::OK);
    let open_body = String::from_utf8(
        axum::body::to_bytes(open_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(open_body.contains("Hello from Open AgUiAdapter!"));

    // 3. Verify OpenAPI exposes `/v1/ag-ui`
    let oas = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let oas_str = String::from_utf8(
        axum::body::to_bytes(oas.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(oas_str.contains("/v1/ag-ui"));
}
