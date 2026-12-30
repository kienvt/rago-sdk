#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, DataClassification, HookRegistry, Message, MockModel, Principal, Storage,
};
use rago_knowledge::KnowledgeEngineBuilder;
use rago_server::{
    AgentRegistry, ApiKeyPrincipal, AppState, ServerAuth, ServerAuthorizer, build_router,
};
use rago_storage::SqliteStore;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&bytes)}))
}

fn build_auth() -> ServerAuth {
    ServerAuth::disabled()
        .with_api_key(
            "key-a-alice",
            ApiKeyPrincipal {
                subject_id: "alice".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["viewer".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level2Internal,
            },
        )
        .with_api_key(
            "key-a-bob",
            ApiKeyPrincipal {
                subject_id: "bob".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["viewer".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level2Internal,
            },
        )
        .with_api_key(
            "key-a-admin",
            ApiKeyPrincipal {
                subject_id: "admin-a".to_string(),
                tenant_id: "tenant-a".to_string(),
                roles: vec!["admin".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level3Confidential,
            },
        )
        .with_api_key(
            "key-b-mallory",
            ApiKeyPrincipal {
                subject_id: "mallory".to_string(),
                tenant_id: "tenant-b".to_string(),
                roles: vec!["viewer".to_string()],
                department_ids: Vec::new(),
                clearance_level: DataClassification::Level2Internal,
            },
        )
}

#[tokio::test]
async fn s19_s20_s24_server_tenant_kb_isolation_erasure_and_run_stream_cancel_authz() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let engine = Arc::new(KnowledgeEngineBuilder::default().build());

    let model = Arc::new(MockModel::new("mock", "m"));
    model.push_text("Alice confidential streaming answer");

    let spec = AgentSpec::from_yaml_str(
        r#"
id: agent-1
name: "Agent 1"
instructions: "Help."
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#,
    )
    .unwrap();
    let agent = Arc::new(
        rago_agent::Agent::new(
            spec.clone(),
            model,
            ToolRegistry::new(),
            HookRegistry::new(),
        )
        .with_storage(storage.clone()),
    );
    let registry = AgentRegistry::new(Arc::new(|_| {
        Err(rago_core::RagoError::InvalidSpec("unused".to_string()))
    }));
    registry.upsert_agent(spec, agent);

    let app = build_router(
        AppState::new(registry, storage.clone())
            .with_knowledge_engine(engine)
            .with_auth(build_auth()),
    );

    // --- S19a & S19b: Knowledge ingest tenant pinning + collision-proof doc_id ---
    // Tenant A ingests doc_id = "shared-id"
    let resp_a = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/ingest")
                .header("authorization", "Bearer key-a-alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "doc_id": "shared-id",
                        "title": "Tai lieu A",
                        "content": "Chinh sach doc quyen alpha_unique_marker_a cua tenant A."
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);

    // Tenant B attempts BOTH:
    //   s19a: spoofing metadata.tenant_id = "tenant-a"
    //   s19b: using the EXACT same doc_id = "shared-id" to overwrite Tenant A's document
    let resp_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/ingest")
                .header("authorization", "Bearer key-b-mallory")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "doc_id": "shared-id",
                        "title": "Poison B",
                        "content": "Noi dung gia mao mallory_poison_marker_b tu tenant B.",
                        "metadata": {"tenant_id": "tenant-a"}
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);

    // s19a: Tenant A searching for mallory_poison_marker_b MUST get 0 hits!
    let search_poison = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/search")
                .header("authorization", "Bearer key-a-alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"query": "mallory_poison_marker_b", "mode": "lexical_only"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_poison.status(), StatusCode::OK);
    let poison_json = body_json(search_poison).await;
    assert_eq!(
        poison_json["count"], 0,
        "S19a: tenant B poisoned tenant A's KB: {poison_json}"
    );

    // s19b: Tenant A's own doc_id "shared-id" MUST still exist and be searchable!
    let search_a = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/knowledge/search")
                .header("authorization", "Bearer key-a-alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"query": "alpha_unique_marker_a", "mode": "lexical_only"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_a.status(), StatusCode::OK);
    let a_json = body_json(search_a).await;
    assert!(
        a_json["count"].as_u64().unwrap_or(0) >= 1,
        "S19b: tenant B overwrote tenant A's doc with same doc_id! {a_json}"
    );
    assert_eq!(a_json["hits"][0]["doc_id"], "shared-id");

    // --- S20: Viewer Bob MUST NOT erase Alice's data in same tenant ---
    storage
        .append_message_with_subject(
            "sess-alice",
            "tenant-a",
            Some("alice"),
            &Message::user("msg 1"),
        )
        .await
        .unwrap();
    storage
        .append_message_with_subject(
            "sess-alice",
            "tenant-a",
            Some("alice"),
            &Message::user("msg 2"),
        )
        .await
        .unwrap();

    let bob_erase = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/subjects/alice")
                .header("authorization", "Bearer key-a-bob")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        bob_erase.status(),
        StatusCode::FORBIDDEN,
        "S20: viewer bob must NOT erase alice's data"
    );
    assert_eq!(
        storage.list_messages("sess-alice", 10).await.unwrap().len(),
        2
    );

    // Admin (or Alice herself) CAN erase Alice's data.
    let admin_erase = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/subjects/alice")
                .header("authorization", "Bearer key-a-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_erase.status(), StatusCode::OK);
    assert_eq!(
        storage.list_messages("sess-alice", 10).await.unwrap().len(),
        0
    );

    // --- S24a & S24b: Same-tenant viewer Bob MUST NOT stream or cancel Alice's run ---
    let create_run = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("authorization", "Bearer key-a-alice")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "agent_id": "agent-1",
                        "message": "hello",
                        "stream": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_run.status(), StatusCode::OK);
    let run_id = body_json(create_run).await["run_id"]
        .as_str()
        .unwrap()
        .to_string();

    // s24a: Bob cannot stream Alice's run
    let bob_stream = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/runs/{run_id}/stream"))
                .header("authorization", "Bearer key-a-bob")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        bob_stream.status(),
        StatusCode::FORBIDDEN,
        "S24a: viewer bob must NOT stream alice's run"
    );

    // s24b: Bob cannot cancel Alice's run
    let bob_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run_id}/cancel"))
                .header("authorization", "Bearer key-a-bob")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        bob_cancel.status(),
        StatusCode::FORBIDDEN,
        "S24b: viewer bob must NOT cancel alice's run"
    );

    // Alice CAN stream and cancel her own run.
    let alice_cancel = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/runs/{run_id}/cancel"))
                .header("authorization", "Bearer key-a-alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_cancel.status(), StatusCode::OK);

    // Pluggable ServerAuthorizer allows custom domain roles (e.g. "dpo") without hardcoding business logic!
    struct DpoAuthorizer;
    impl ServerAuthorizer for DpoAuthorizer {
        fn can_erase_subject(&self, principal: &Principal, target: &str) -> bool {
            principal.subject_id == target || principal.roles.iter().any(|r| r == "dpo")
        }
        fn can_access_run(&self, principal: &Principal, owner: Option<&str>) -> bool {
            owner.is_none_or(|o| o == principal.subject_id)
        }
    }
    let custom_auth = ServerAuth::disabled().with_api_key(
        "key-dpo",
        ApiKeyPrincipal {
            subject_id: "dpo-1".to_string(),
            tenant_id: "tenant-a".to_string(),
            roles: vec!["dpo".to_string()],
            department_ids: Vec::new(),
            clearance_level: DataClassification::Level2Internal,
        },
    );
    let empty_registry = AgentRegistry::new(Arc::new(|_| {
        Err(rago_core::RagoError::InvalidSpec("unused".to_string()))
    }));
    let custom_app = build_router(
        AppState::new(empty_registry, storage)
            .with_auth(custom_auth)
            .with_authorizer(Arc::new(DpoAuthorizer)),
    );
    let dpo_erase = custom_app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/subjects/alice")
                .header("authorization", "Bearer key-dpo")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dpo_erase.status(), StatusCode::OK);
}
