//! Embeds an agent into a web application that already has its own login, database and routes.
//! `docs/INTEGRATION_GUIDE.md` walks through it.
//!
//! ```bash
//! cargo run -p rago-examples --bin embed_in_app            # runs a self-check and exits
//! cargo run -p rago-examples --bin embed_in_app -- --serve # listens on 127.0.0.1:8088
//! curl -N -H 'x-demo-user: lan' -d '{"session":"s1","text":"12% của 350000 là bao nhiêu?"}' \
//!   -H 'content-type: application/json' http://127.0.0.1:8088/chat
//! ```

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::routing::{delete, post};
use axum::{Json, Router};
use futures::{Stream, StreamExt};
use rago::{
    Agent, AgentSpec, CalculatorTool, DataClassification, HookRegistry, Member, MockModel, Model,
    ModelResponse, Principal, RagoError, RunContext, RunEvent, RunInput, SqliteStore, Storage,
    TokenUsage, ToolCallRequest, ToolRegistry,
};
use serde::Deserialize;
use tower::ServiceExt;

const SPEC: &str = r#"
id: support
name: Trợ lý hỗ trợ
instructions: Bạn là trợ lý của cửa hàng. Dùng calculator khi cần tính toán.
model:
  provider: openai-compat
  model_id: your-model
  base_url: http://127.0.0.1:8000/v1
  api_key_env: LLM_API_KEY
  context_window_tokens: 32000
tools: [calculator]
budget:
  max_turns: 6
  max_tool_calls: 10
history:
  max_turns: 8
events:
  hide_reasoning: true
  hide_tool_args: true
  hide_tool_output: true
"#;

#[derive(Clone)]
struct App {
    agent: Arc<Agent>,
    storage: Arc<dyn Storage>,
}

#[derive(Deserialize)]
struct ChatRequest {
    session: String,
    text: String,
}

/// Stands in for the login the application already has.
fn current_user(headers: &HeaderMap) -> Result<Principal, StatusCode> {
    let user = headers
        .get("x-demo-user")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(Principal {
        subject_id: user.to_string(),
        tenant_id: "shop-1".to_string(),
        roles: Vec::new(),
        department_ids: Vec::new(),
        clearance_level: DataClassification::Level2Internal,
    })
}

/// A session belongs to whoever started it.
async fn check_owner(app: &App, session: &str, user: &Principal) -> Result<(), StatusCode> {
    let owner = app
        .storage
        .get_session_owner(session)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match owner {
        Some(owner)
            if owner.tenant_id != user.tenant_id
                || owner.subject_id.as_ref() != Some(&user.subject_id) =>
        {
            Err(StatusCode::FORBIDDEN)
        }
        _ => Ok(()),
    }
}

async fn chat(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let user = current_user(&headers)?;
    check_owner(&app, &req.session, &user).await?;
    let mut ctx = RunContext::new()
        .with_tenant_id(&user.tenant_id)
        .with_session_id(&req.session);
    ctx.principal = Some(user);

    let events = app
        .agent
        .run_stream(ctx, RunInput::new(req.text))
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(Sse::new(events.filter_map(|event| async move {
        let event = match event {
            Ok(RunEvent::TextDelta { text }) => Event::default().event("text").data(text),
            Ok(RunEvent::ToolCallRequested { tool_name, .. }) => {
                Event::default().event("tool").data(tool_name)
            }
            Ok(RunEvent::RunCompleted { output }) => {
                Event::default().event("done").data(output.run_id)
            }
            // Keep the details in the log; provider messages are not meant for users.
            Err(_) | Ok(RunEvent::RunFailed { .. }) => Event::default()
                .event("error")
                .data("Có lỗi, vui lòng thử lại."),
            Ok(_) => return None,
        };
        Some(Ok(event))
    })))
}

async fn forget(
    State(app): State<App>,
    headers: HeaderMap,
    Path(session): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let user = current_user(&headers)?;
    check_owner(&app, &session, &user).await?;
    app.storage
        .delete_session(&user.tenant_id, &session)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::NO_CONTENT)
}

fn build(model: Arc<dyn Model>, storage: Arc<dyn Storage>) -> Result<Router, RagoError> {
    let mut tools = ToolRegistry::new();
    tools.register(CalculatorTool);
    let agent = Agent::new(
        AgentSpec::from_yaml_str(SPEC)?,
        model,
        tools,
        HookRegistry::new(),
    )
    .with_storage(Arc::clone(&storage));
    Ok(Router::new()
        .route("/chat", post(chat))
        .route("/chat/{session}", delete(forget))
        .with_state(App {
            agent: Arc::new(agent),
            storage,
        }))
}

/// Replays a fixed conversation, so that the example runs without an API key.
fn scripted_model() -> Arc<MockModel> {
    let model = MockModel::new("mock", "scripted");
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "calculator".to_string(),
            arguments: serde_json::json!({ "expression": "350000 * 12 / 100" }),
        }],
        usage: TokenUsage::default(),
    });
    model.push_text("12% của 350.000 đồng là 42.000 đồng.");
    Arc::new(model)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn Storage> = Arc::new(SqliteStore::connect("sqlite::memory:").await?);
    let app = build(scripted_model(), Arc::clone(&storage))?;

    if std::env::args().any(|arg| arg == "--serve") {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:8088").await?;
        println!("listening on http://127.0.0.1:8088");
        axum::serve(listener, app).await?;
        return Ok(());
    }

    let request = |method: &str, path: &str, user: &str, body: &str| {
        axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("x-demo-user", user)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
    };
    let ask = r#"{"session":"s1","text":"12% của 350000 là bao nhiêu?"}"#;
    let response = app
        .clone()
        .oneshot(request("POST", "/chat", "lan", ask)?)
        .await?;
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    println!("{}", String::from_utf8_lossy(&body));

    let other = app
        .clone()
        .oneshot(request("POST", "/chat", "minh", ask)?)
        .await?;
    println!("another user on the same session: {}", other.status());

    let sessions = storage.list_sessions("shop-1", Some("lan"), 10, 0).await?;
    println!("stored messages: {}", sessions[0].message_count);
    let deleted = app
        .oneshot(request("DELETE", "/chat/s1", "lan", "")?)
        .await?;
    println!("delete the session: {}", deleted.status());
    Ok(())
}
