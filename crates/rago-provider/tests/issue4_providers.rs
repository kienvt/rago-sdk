#![cfg(all(
    feature = "anthropic",
    feature = "gemini",
    feature = "openai",
    feature = "openai-compat"
))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Regression tests for the provider findings of issue #4.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use rago_core::{
    ContentPart, MALFORMED_TOOL_ARGS_KEY, Message, Model, ModelRequest, ModelStreamChunk,
    ProviderErrorCode, RagoError, ResponseFormat, TaintLevel, ToolChoice, ToolDefinition,
};
use rago_provider::{
    AnthropicConfig, AnthropicMessagesModel, FallbackModel, GeminiConfig, GeminiModel,
    OpenAiCompatConfig, OpenAiCompatModel, OpenAiConfig, OpenAiResponsesModel, RetryPolicy,
    ThinkTagMode,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn event(kind: &str, mut data: Value) -> String {
    data["type"] = json!(kind);
    format!("event: {kind}\ndata: {data}\n\n")
}

fn block(index: u32, start: Value, deltas: &[Value]) -> String {
    let mut out = event(
        "content_block_start",
        json!({ "index": index, "content_block": start }),
    );
    for delta in deltas {
        out += &event(
            "content_block_delta",
            json!({ "index": index, "delta": delta }),
        );
    }
    out + &event("content_block_stop", json!({ "index": index }))
}

fn chat(delta: Value, finish: Value) -> String {
    let choice = json!({ "index": 0, "delta": delta, "finish_reason": finish });
    format!("data: {}\n\n", json!({ "id": "x", "choices": [choice] }))
}

async fn serve(status: u16, body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status).set_body_raw(
            body.to_string(),
            if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            },
        ))
        .mount(&server)
        .await;
    server
}

async fn stream(model: &dyn Model, req: ModelRequest) -> Result<Vec<ModelStreamChunk>, RagoError> {
    model
        .generate_stream(req, CancellationToken::new())
        .await?
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

async fn sent(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    serde_json::from_slice(&requests.last().unwrap().body).unwrap()
}

fn ask() -> ModelRequest {
    ModelRequest {
        messages: vec![Message::user("hỏi")],
        ..Default::default()
    }
}

fn no_retry() -> RetryPolicy {
    RetryPolicy {
        max_retries: 0,
        base_delay_ms: 1,
        max_delay_ms: 10,
    }
}

fn claude(url: &str) -> AnthropicMessagesModel {
    AnthropicMessagesModel::new(AnthropicConfig::new("k", "m").with_base_url(url)).unwrap()
}

fn compat(url: &str) -> OpenAiCompatConfig {
    OpenAiCompatConfig::new(url, "m").with_retry(no_retry())
}

#[tokio::test]
async fn i121_i122_each_reasoning_block_is_reported_and_sent_back_verbatim() {
    let thinking = |i, parts: &[&str], sig: &str| {
        let mut deltas: Vec<Value> = parts
            .iter()
            .map(|t| json!({ "type": "thinking_delta", "thinking": t }))
            .collect();
        deltas.push(json!({ "type": "signature_delta", "signature": sig }));
        let start = json!({ "type": "thinking", "thinking": "", "signature": "" });
        block(i, start, &deltas)
    };
    let body = event("message_start", json!({ "message": { "usage": {} } }))
        + &thinking(0, &["mộ", "t"], "SIG1")
        + &block(
            1,
            json!({ "type": "redacted_thinking", "data": "ENC" }),
            &[],
        )
        + &thinking(2, &["hai"], "SIG2")
        + &event("message_stop", json!({}));
    let server = serve(200, &body).await;
    let model = claude(&server.uri());
    let blocks: Vec<ContentPart> = stream(&model, ask())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|c| match c {
            ModelStreamChunk::ThinkingBlock(part) => Some(part),
            _ => None,
        })
        .collect();
    let mut req = ask();
    req.messages.push(Message::assistant_with_parts(blocks));
    stream(&model, req).await.unwrap();
    assert_eq!(
        sent(&server).await["messages"][1]["content"],
        json!([
            { "type": "thinking", "thinking": "một", "signature": "SIG1" },
            { "type": "redacted_thinking", "data": "ENC" },
            { "type": "thinking", "thinking": "hai", "signature": "SIG2" }
        ])
    );
}

#[tokio::test]
async fn i124_claude_json_mode_sends_an_instruction_instead_of_a_rejected_schema() {
    let server = serve(200, &event("message_stop", json!({}))).await;
    let req = ModelRequest {
        response_format: Some(ResponseFormat::JsonObject),
        ..ask()
    };
    stream(&claude(&server.uri()), req).await.unwrap();
    let body = sent(&server).await;
    assert!(body.get("output_config").is_none());
    assert!(body["system"].to_string().contains("JSON object"));
}

#[tokio::test]
async fn i125_a_long_retry_after_goes_straight_to_the_backup_model() {
    let busy = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "5"))
        .expect(1)
        .mount(&busy)
        .await;
    let backup = serve(200, &chat(json!({ "content": "dự phòng" }), json!("stop"))).await;
    let policy = RetryPolicy {
        max_retries: 3,
        base_delay_ms: 1,
        max_delay_ms: 100,
    };
    let model = |url: &str| -> Arc<dyn Model> {
        Arc::new(OpenAiCompatModel::new(compat(url).with_retry(policy)).unwrap())
    };
    let chain = FallbackModel::new(vec![model(&busy.uri()), model(&backup.uri())]).unwrap();
    let started = Instant::now();
    let chunks = stream(&chain, ask()).await.unwrap();
    assert!(chunks.contains(&ModelStreamChunk::TextDelta("dự phòng".into())));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn i127_responses_api_reports_malformed_arguments_as_a_correctable_call() {
    let item = json!({
        "type": "function_call", "id": "fc", "call_id": "c1", "name": "list", "arguments": "{\"a\":1"
    });
    let body = event(
        "response.output_item.done",
        json!({ "output_index": 0, "item": item }),
    ) + &event(
        "response.completed",
        json!({ "response": { "status": "completed" } }),
    );
    let server = serve(200, &body).await;
    let config = OpenAiConfig::new("k", "m").with_base_url(server.uri());
    let chunks = stream(&OpenAiResponsesModel::new(config).unwrap(), ask())
        .await
        .unwrap();
    assert!(chunks.iter().any(|c| matches!(
        c,
        ModelStreamChunk::ToolCall(tc)
            if tc.call_id == "c1" && tc.arguments.get(MALFORMED_TOOL_ARGS_KEY).is_some()
    )));
}

#[tokio::test]
async fn i131_inline_reasoning_is_split_from_the_answer() {
    for (mode, first) in [
        (ThinkTagMode::Auto, "<think>nháp "),
        (ThinkTagMode::ImplicitOpen, "nháp "),
    ] {
        let body = chat(json!({ "content": first }), Value::Null)
            + &chat(json!({ "content": "</thi" }), Value::Null)
            + &chat(json!({ "content": "nk>\n\nĐáp án" }), json!("stop"));
        let server = serve(200, &body).await;
        let config = compat(&server.uri()).with_think_tag_mode(mode);
        let chunks = stream(&OpenAiCompatModel::new(config).unwrap(), ask())
            .await
            .unwrap();
        assert!(chunks.contains(&ModelStreamChunk::ThinkingDelta("nháp ".into())));
        assert!(chunks.contains(&ModelStreamChunk::TextDelta("Đáp án".into())));
        assert_eq!(
            chunks
                .iter()
                .filter(|c| matches!(c, ModelStreamChunk::TextDelta(_)))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn i134_context_overflow_has_its_own_error_code() {
    let body = json!({ "error": { "code": "context_length_exceeded", "message": "too long" } });
    let server = serve(400, &body.to_string()).await;
    let err = stream(
        &OpenAiCompatModel::new(compat(&server.uri())).unwrap(),
        ask(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        RagoError::Provider {
            code: ProviderErrorCode::ContextLengthExceeded,
            ..
        }
    ));
}

#[tokio::test]
async fn i150_tool_choice_and_parallel_calls_reach_every_provider() {
    let tool = ToolDefinition {
        name: "list".into(),
        description: "list".into(),
        parameters_schema: json!({ "type": "object", "properties": {} }),
        capabilities: vec![],
        default_taint: TaintLevel::Trusted,
    };
    let req = ModelRequest {
        tools: vec![tool],
        tool_choice: Some(ToolChoice::Tool {
            name: "list".into(),
        }),
        parallel_tool_calls: Some(false),
        ..ask()
    };
    let server = serve(200, "").await;
    let url = server.uri();

    let _ = stream(&claude(&url), req.clone()).await;
    assert_eq!(
        sent(&server).await["tool_choice"],
        json!({ "type": "tool", "name": "list", "disable_parallel_tool_use": true })
    );

    let _ = stream(&OpenAiCompatModel::new(compat(&url)).unwrap(), req.clone()).await;
    let body = sent(&server).await;
    assert_eq!(
        body["tool_choice"],
        json!({ "type": "function", "function": { "name": "list" } })
    );
    assert_eq!(body["parallel_tool_calls"], json!(false));

    let openai = OpenAiConfig::new("k", "m").with_base_url(&url);
    let _ = stream(&OpenAiResponsesModel::new(openai).unwrap(), req.clone()).await;
    let body = sent(&server).await;
    assert_eq!(
        body["tool_choice"],
        json!({ "type": "function", "name": "list" })
    );
    assert_eq!(body["parallel_tool_calls"], json!(false));

    let gemini = GeminiConfig::new("k", "m").with_base_url(&url);
    let _ = stream(&GeminiModel::new(gemini).unwrap(), req).await;
    assert_eq!(
        sent(&server).await["toolConfig"]["functionCallingConfig"],
        json!({ "mode": "ANY", "allowedFunctionNames": ["list"] })
    );
}

/// Sends the headers and a role-only chunk, waits, then answers.
async fn slow_server(delay: Duration) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                let role = chat(json!({ "role": "assistant", "content": "" }), Value::Null);
                let _ = socket
                    .write_all((head.to_string() + &role).as_bytes())
                    .await;
                let _ = socket.flush().await;
                tokio::time::sleep(delay).await;
                let answer = chat(json!({ "content": "chậm" }), json!("stop"));
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    url
}

#[tokio::test]
async fn i152_first_token_timeout_switches_to_the_backup_model() {
    let slow = slow_server(Duration::from_secs(3)).await;
    let backup = serve(200, &chat(json!({ "content": "nhanh" }), json!("stop"))).await;
    let primary = compat(&slow).with_first_token_timeout(Duration::from_millis(200));
    let chain = FallbackModel::new(vec![
        Arc::new(OpenAiCompatModel::new(primary).unwrap()),
        Arc::new(OpenAiCompatModel::new(compat(&backup.uri())).unwrap()),
    ])
    .unwrap();
    let chunks = stream(&chain, ask()).await.unwrap();
    assert!(chunks.contains(&ModelStreamChunk::TextDelta("nhanh".into())));
}
