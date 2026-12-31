#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Regression tests for the server findings of issue #4.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;

use rago_agent::ToolRegistry;
use rago_core::{
    AgentSpec, ContentPart, DataClassification, HookRegistry, Message, MockModel, ModelResponse,
    RagoError, RunContext, Storage, TaintLevel, Tool, ToolCallRequest, ToolCapability,
    ToolDefinition, ToolOutput,
};
use rago_knowledge::{Document, InMemoryVectorStore, KnowledgeBase, LocalHashEmbedder};
use rago_security::{PolicyGate, SecurityGuard};
use rago_server::{AgentRegistry, ApiKeyPrincipal, AppState, ServerAuth, build_router};
use rago_storage::InMemoryStore;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Transfer(Arc<AtomicUsize>);

#[async_trait]
impl Tool for Transfer {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "transfer".into(),
            description: "transfer".into(),
            parameters_schema: json!({ "type": "object", "properties": {} }),
            capabilities: vec![ToolCapability::ExternalWrite],
            default_taint: TaintLevel::Trusted,
        }
    }
    async fn execute(&self, _: &RunContext, _: Value) -> Result<ToolOutput, RagoError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("sent"))
    }
}

struct Setup {
    state: AppState,
    store: Arc<InMemoryStore>,
    model: Arc<MockModel>,
    executed: Arc<AtomicUsize>,
}

fn setup() -> Setup {
    let (store, model) = (
        Arc::new(InMemoryStore::new()),
        Arc::new(MockModel::new("mock", "m")),
    );
    let executed = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Transfer(executed.clone()));
    let policy = PolicyGate::from_toml_str("default_decision = \"ask\"").unwrap();
    let registry = AgentRegistry::with_fixed_model(
        model.clone(),
        tools,
        HookRegistry::new(),
        Some(SecurityGuard::new(policy, Default::default())),
        Some(store.clone()),
    );
    registry
        .upsert_spec(
            AgentSpec::from_yaml_str(
                "id: a\nname: a\ninstructions: x\nmodel: { provider: mock, model_id: m }\nguardian: { enabled: false }\n",
            )
            .unwrap(),
        )
        .unwrap();
    let mut auth = ServerAuth::disabled();
    for name in ["a", "b"] {
        auth = auth.with_api_key(
            format!("key-{name}"),
            ApiKeyPrincipal {
                subject_id: format!("user-{name}"),
                tenant_id: format!("tenant-{name}"),
                roles: vec![],
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        );
    }
    Setup {
        state: AppState::new(registry, store.clone()).with_auth(auth),
        store,
        model,
        executed,
    }
}

async fn send(state: &AppState, who: &str, method: &str, path: &str, body: Value) -> (u16, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer key-{who}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = build_router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn agui(run_id: &str) -> Value {
    json!({
        "threadId": format!("thread-{run_id}"), "runId": run_id,
        "messages": [{ "id": "1", "role": "user", "content": "chuyển tiền" }]
    })
}

fn ask_to_transfer(model: &MockModel) {
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".into(),
            name: "transfer".into(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    model.push_text("xong");
}

#[tokio::test]
async fn i119_finished_agui_runs_are_released_but_paused_ones_stay() {
    let mut s = setup();
    s.state = s.state.with_run_ttl(Duration::ZERO);
    ask_to_transfer(&s.model);
    let (_, body) = send(&s.state, "a", "POST", "/v1/ag-ui/a", agui("paused")).await;
    assert!(body.contains("\"interrupt\""), "{body}");
    for i in 0..5 {
        s.model.push_text("ok");
        let (status, _) = send(&s.state, "a", "POST", "/v1/ag-ui/a", agui(&format!("r{i}"))).await;
        assert_eq!(status, 200);
    }
    s.state.evict_expired_runs().await;
    assert_eq!(s.state.active_runs_count().await, 1);
}

#[tokio::test]
async fn s34_only_an_explicit_approval_runs_the_tool() {
    for (resume, expected) in [
        (json!({ "status": "cancelled" }), 0),
        (json!({}), 0),
        (json!({ "payload": null }), 0),
        (json!({ "payload": { "approved": "false" } }), 0),
        (json!({ "payload": { "approve": false } }), 0),
        (
            json!({ "status": "resolved", "payload": { "approved": true } }),
            1,
        ),
    ] {
        let s = setup();
        ask_to_transfer(&s.model);
        let (_, body) = send(&s.state, "a", "POST", "/v1/ag-ui/a", agui("r1")).await;
        let id = body.split("\"interrupts\":[{\"id\":\"").nth(1).unwrap();
        let mut entry = resume.clone();
        entry["interruptId"] = json!(id.split('"').next().unwrap());
        let mut again = agui("r1");
        again["resume"] = json!([entry]);
        send(&s.state, "a", "POST", "/v1/ag-ui/a", again).await;
        assert_eq!(s.executed.load(Ordering::SeqCst), expected, "{resume}");
    }
}

#[tokio::test]
async fn s35_a_client_cannot_reuse_the_run_id_of_another_tenant() {
    let s = setup();
    ask_to_transfer(&s.model);
    let (_, body) = send(
        &s.state,
        "a",
        "POST",
        "/v1/runs",
        json!({ "agent_id": "a", "message": "x" }),
    )
    .await;
    let run: Value = serde_json::from_str(&body).unwrap();
    let id = run["run_id"].as_str().unwrap();

    let (status, body) = send(&s.state, "b", "POST", "/v1/ag-ui/a", agui(id)).await;
    assert_eq!(status, 409, "{body}");

    let (status, body) = send(
        &s.state,
        "a",
        "POST",
        &format!("/v1/runs/{id}/approve"),
        json!({ "checkpoint_id": run["checkpoint_id"], "decision": "approve_once" }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn i128_reingesting_replaces_the_copy_stored_before_ids_were_scoped() {
    let store = Arc::new(InMemoryVectorStore::new());
    let kb = Arc::new(KnowledgeBase::new(
        store.clone(),
        Arc::new(LocalHashEmbedder::default()),
    ));
    // Written the way v0.4.0 did: raw document IDs, whoever the tenant is.
    let legacy = |id: &str, tenant: &str, text: &str| rago_knowledge::VectorRecord {
        id: format!("{id}#{tenant}"),
        doc_id: id.into(),
        text: text.into(),
        embedding: vec![0.1; 8],
        metadata: [("tenant_id".to_string(), json!(tenant))].into(),
    };
    use rago_knowledge::VectorStore;
    store
        .upsert(vec![
            legacy("other", "tenant-a", "khác"),
            legacy("policy", "tenant-a", "mức phạt cũ"),
            legacy("policy", "tenant-b", "của b"),
        ])
        .await
        .unwrap();
    let mut s = setup();
    s.state = s
        .state
        .with_vector_store(store.clone())
        .with_knowledge_base(kb);
    let (status, body) = send(
        &s.state,
        "a",
        "POST",
        "/v1/knowledge/ingest",
        json!({ "doc_id": "policy", "title": "t", "content": "mức phạt mới" }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let left = store
        .search(&[0.0], 10, &rago_core::MetadataFilter::None)
        .await
        .unwrap();
    let mut texts: Vec<_> = left.iter().map(|h| h.text.as_str()).collect();
    texts.sort_unstable();
    assert_eq!(texts, ["của b", "khác", "mức phạt mới"]);
}

#[tokio::test]
async fn s36_embedded_knowledge_base_keeps_tenants_apart() {
    let store = Arc::new(InMemoryVectorStore::new());
    let kb = KnowledgeBase::new(store.clone(), Arc::new(LocalHashEmbedder::default()));
    let doc = |tenant: &str, text: &str| {
        let mut doc = Document::new("rules", "Rules", text);
        doc.metadata.insert("tenant_id".into(), json!(tenant));
        doc
    };
    for tenant in ["tenant-a", "tenant-b", "default", "tenant-a"] {
        kb.ingest_document(&doc(tenant, tenant)).await.unwrap();
    }
    assert_eq!(store.len(), 3);
    let hits = kb
        .search(
            &RunContext::new().with_tenant_id("tenant-a"),
            &rago_core::KnowledgeQuery {
                text: "rules".into(),
                top_k: 5,
                namespace: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].doc_id, "rules", "callers see their own ID");
}

#[tokio::test]
async fn session_api_does_not_expose_provider_reasoning() {
    let s = setup();
    let msg = Message::assistant_with_parts(vec![
        ContentPart::Thinking {
            text: "BÍ MẬT".into(),
            signature: Some("SIG".into()),
        },
        ContentPart::Text {
            text: "chào".into(),
        },
    ]);
    s.store
        .append_message_scoped(
            "s1",
            "tenant-a",
            Some("user-a"),
            DataClassification::Level1Public,
            &msg,
        )
        .await
        .unwrap();
    let (status, body) = send(&s.state, "a", "GET", "/v1/sessions/s1/messages", json!({})).await;
    assert_eq!(status, 200);
    assert!(body.contains("chào") && !body.contains("BÍ MẬT") && !body.contains("SIG"));
}

fn with_admin(s: &mut Setup) {
    let mut auth = s.state.auth.clone();
    for (name, roles) in [("admin", vec!["admin".to_string()]), ("a2", vec![])] {
        auth = auth.with_api_key(
            format!("key-{name}"),
            ApiKeyPrincipal {
                subject_id: format!("user-{name}"),
                tenant_id: "tenant-a".into(),
                roles,
                department_ids: vec![],
                clearance_level: DataClassification::Level2Internal,
            },
        );
    }
    s.state = s.state.clone().with_auth(auth);
}

async fn get(state: &AppState, who: &str, path: &str) -> (u16, Value) {
    let (status, body) = send(state, who, "GET", path, json!({})).await;
    (status, serde_json::from_str(&body).unwrap())
}

#[tokio::test]
async fn i132_i147_i148_sessions_and_runs_can_be_browsed_and_deleted_by_their_owner() {
    let mut s = setup();
    with_admin(&mut s);
    for (who, session) in [("a", "s1"), ("a", "s2"), ("a2", "s3")] {
        s.model.push_text(format!("đáp {session}"));
        let body =
            json!({ "agent_id": "a", "message": format!("hỏi {session}"), "session_id": session });
        let (status, body) = send(&s.state, who, "POST", "/v1/runs", body).await;
        assert_eq!(status, 200, "{body}");
    }
    let count = async |who: &str, path: &str| get(&s.state, who, path).await.1["count"].clone();

    assert_eq!(count("a", "/v1/sessions").await, 2);
    assert_eq!(count("a", "/v1/sessions?limit=1&offset=1").await, 1);
    assert_eq!(count("a2", "/v1/sessions?subject_id=user-a").await, 1);
    assert_eq!(count("admin", "/v1/sessions").await, 3);
    assert_eq!(count("admin", "/v1/sessions?subject_id=user-a").await, 2);
    assert_eq!(count("b", "/v1/sessions").await, 0);

    assert_eq!(count("a", "/v1/runs?status=completed&agent_id=a").await, 2);
    assert_eq!(count("a", "/v1/runs?status=failed").await, 0);
    assert_eq!(
        count("a", "/v1/runs?created_from=2999-01-01T00:00:00Z").await,
        0
    );
    assert_eq!(
        count("a", "/v1/runs?created_to=2999-01-01T00:00:00Z").await,
        2
    );
    // One page is filled with the caller's own runs, whoever ran last.
    assert_eq!(count("a", "/v1/runs?limit=2").await, 2);

    let (_, runs) = get(&s.state, "a", "/v1/runs?session_id=s1").await;
    let messages = format!(
        "/v1/runs/{}/messages",
        runs["runs"][0]["run_id"].as_str().unwrap()
    );
    let (status, body) = get(&s.state, "a", &messages).await;
    assert_eq!((status, body["count"].as_u64()), (200, Some(2)));
    assert!(body.to_string().contains("đáp s1"));
    assert_eq!(get(&s.state, "a2", &messages).await.0, 403);

    let delete = async |who: &str| {
        send(&s.state, who, "DELETE", "/v1/sessions/s1", json!({}))
            .await
            .0
    };
    assert_eq!(delete("a2").await, 403);
    assert_eq!(delete("b").await, 403);
    assert_eq!(delete("a").await, 204);
    assert_eq!(delete("a").await, 404);
    assert_eq!(count("a", "/v1/sessions").await, 1);
    assert_eq!(count("a", "/v1/runs").await, 1);
}

#[tokio::test]
async fn i147_a_session_waiting_for_approval_can_be_deleted_and_old_ones_expire() {
    let s = setup();
    s.model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c".into(),
            name: "transfer".into(),
            arguments: json!({}),
        }],
        usage: Default::default(),
    });
    let body = json!({ "agent_id": "a", "message": "chuyển", "session_id": "s1" });
    let (_, body) = send(&s.state, "a", "POST", "/v1/runs", body).await;
    assert!(body.contains("checkpoint"), "{body}");
    let (status, _) = send(&s.state, "a", "DELETE", "/v1/sessions/s1", json!({})).await;
    assert_eq!(status, 204);
    assert_eq!(s.executed.load(Ordering::SeqCst), 0);

    let mut old = Message::user("cũ");
    old.timestamp -= chrono::Duration::days(3);
    for (session, msg) in [("old", &old), ("new", &Message::user("mới"))] {
        s.store
            .append_message_scoped(
                session,
                "tenant-a",
                Some("user-a"),
                DataClassification::Level1Public,
                msg,
            )
            .await
            .unwrap();
    }
    let task = s
        .state
        .spawn_session_retention(Duration::from_secs(86_400), Duration::from_secs(3_600));
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();
    assert!(s.store.list_messages("old", 5).await.unwrap().is_empty());
    assert_eq!(s.store.list_messages("new", 5).await.unwrap().len(), 1);
}

#[tokio::test]
async fn i135_agents_can_be_removed_by_an_admin_and_by_deleting_their_file() {
    let mut s = setup();
    with_admin(&mut s);
    let delete = async |who: &str| {
        send(&s.state, who, "DELETE", "/v1/agents/a", json!({}))
            .await
            .0
    };
    assert_eq!(delete("a").await, 403);
    assert_eq!(delete("admin").await, 204);
    assert_eq!(delete("admin").await, 404);
    let (status, _) = send(
        &s.state,
        "a",
        "POST",
        "/v1/runs",
        json!({ "agent_id": "a", "message": "x" }),
    )
    .await;
    assert_eq!(status, 404);

    let dir = tempfile::tempdir().unwrap();
    let yaml = |id: &str| {
        format!("id: {id}\nname: {id}\ninstructions: x\nmodel: {{ provider: mock, model_id: m }}\n")
    };
    let registry = &s.state.registry;
    registry
        .upsert_spec(AgentSpec::from_yaml_str(&yaml("api")).unwrap())
        .unwrap();
    for id in ["one", "two"] {
        std::fs::write(dir.path().join(format!("{id}.yaml")), yaml(id)).unwrap();
    }
    assert_eq!(registry.reload_from_dir(dir.path()).unwrap(), 2);
    std::fs::remove_file(dir.path().join("one.yaml")).unwrap();
    assert_eq!(registry.reload_from_dir(dir.path()).unwrap(), 1);
    assert!(registry.get("one").is_none());
    assert!(registry.get("two").is_some());
    assert!(registry.get("api").is_some(), "not loaded from a file");
}

#[test]
fn i153_i155_tools_are_declared_in_the_platform_config() {
    let config: rago_server::PlatformConfig = toml::from_str(
        r#"
[tools]
calculator = true
searxng_url = "http://search.internal:8080"

[[tools.http]]
name = "get_order"
description = "Looks up one order."
url = "https://api.example.com/orders/{id}"
parameters = [{ name = "id", required = true }]
"#,
    )
    .unwrap();
    let registry = config.tools.build_registry().unwrap();
    for name in ["calculator", "web_search", "get_order"] {
        assert!(registry.get(name).is_some(), "{name}");
    }
    let mut twice = config.tools;
    twice.http.push(twice.http[0].clone());
    assert!(twice.build_registry().is_err());
}
