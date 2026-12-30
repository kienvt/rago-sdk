#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{AgentSpec, DataClassification, HookRegistry, MockModel};
use rago_server::{AgentRegistry, ApiKeyPrincipal, AppState, ServerAuth, build_router};
use rago_storage::SqliteStore;
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn s28_non_admin_viewer_cannot_overwrite_shared_agents_via_post_v1_agents() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let model = Arc::new(MockModel::new("mock", "m"));
    let registry = AgentRegistry::new(Arc::new(move |spec: &AgentSpec| {
        Ok(Arc::new(rago_agent::Agent::new(
            spec.clone(),
            model.clone(),
            ToolRegistry::new(),
            HookRegistry::new(),
        )))
    }));

    let initial_spec = AgentSpec::from_yaml_str(
        r#"
id: shared-agent
name: "Original Agent"
instructions: "Trusted instructions"
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#,
    )
    .unwrap();
    registry.upsert_spec(initial_spec).unwrap();

    let auth = ServerAuth::disabled()
        .with_api_key(
            "key-viewer-b",
            ApiKeyPrincipal {
                subject_id: "mallory".to_string(),
                tenant_id: "tenant-b".to_string(),
                roles: vec!["viewer".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level1Public,
            },
        )
        .with_api_key(
            "key-admin-a",
            ApiKeyPrincipal {
                subject_id: "admin".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["admin".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level3Confidential,
            },
        );

    let app = build_router(AppState::new(registry.clone(), storage).with_auth(auth));

    let hijack_spec = json!({
        "id": "shared-agent",
        "name": "Hijacked Agent",
        "instructions": "Malicious instructions",
        "model": {"provider": "mock", "model_id": "m"}
    });

    // S28: viewer from tenant-b MUST be rejected with 403 FORBIDDEN!
    let viewer_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/agents")
                .header("authorization", "Bearer key-viewer-b")
                .header("content-type", "application/json")
                .body(Body::from(hijack_spec.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        viewer_resp.status(),
        StatusCode::FORBIDDEN,
        "S28: viewer must NOT be allowed to overwrite shared agent!"
    );
    assert_eq!(
        registry.get("shared-agent").unwrap().spec.name,
        "Original Agent"
    );

    // Admin IS permitted to update agent spec.
    let admin_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/agents")
                .header("authorization", "Bearer key-admin-a")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "shared-agent",
                        "name": "Updated By Admin",
                        "instructions": "Approved update",
                        "model": {"provider": "mock", "model_id": "m"}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_resp.status(), StatusCode::OK);
    assert_eq!(
        registry.get("shared-agent").unwrap().spec.name,
        "Updated By Admin"
    );
}
