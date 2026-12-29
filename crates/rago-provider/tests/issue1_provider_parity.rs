#![cfg(feature = "openai-compat")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use rago_core::{
    Message, Model, ModelRequest, ModelSpec, ModelStreamChunk, ProviderErrorCode, RagoError,
    ResponseFormat, RunContext, ToolDefinition,
};
use rago_provider::{
    ApiKeyResolver, OpenAiCompatConfig, OpenAiCompatModel, ProviderRegistry, RetryPolicy,
    strip_null_optional_fields,
};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

#[tokio::test]
async fn issue1_1_15_8_29_30_compat_params_extra_body_stream_usage_response_format_exact_url() {
    let server = MockServer::start().await;

    // Verify #1 (top_p, frequency_penalty, presence_penalty, reasoning_effort, extra_body),
    // #8 (json_object), #15 (stream_options.include_usage), #29 (non-strict tool schema by default),
    // and #30 (exact endpoint URL without auto-appending /v1).
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"ok\\\":true}\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":14,\"completion_tokens\":6,\"total_tokens\":20}}\n\n",
        "data: [DONE]\n\n"
    );

    Mock::given(method("POST"))
        .and(path("/custom/vllm/chat/completions"))
        .and(body_partial_json(json!({
            "reasoning_effort": "low",
            "chat_template_kwargs": { "enable_thinking": false },
            "stream": true,
            "stream_options": { "include_usage": true },
            "response_format": { "type": "json_object" }
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let full_url = format!("{}/custom/vllm/chat/completions", server.uri());
    let model = OpenAiCompatModel::new(OpenAiCompatConfig::new(&full_url, "qwen3-32b")).unwrap();

    let mut extra = Map::new();
    extra.insert(
        "chat_template_kwargs".to_string(),
        json!({ "enable_thinking": false }),
    );

    let req = ModelRequest {
        model_id: "qwen3-32b".to_string(),
        messages: vec![Message::user("Trả về JSON")],
        tools: vec![ToolDefinition {
            name: "search".to_string(),
            description: "Search docs".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }),
            capabilities: vec![],
            default_taint: Default::default(),
        }],
        top_p: Some(0.9),
        frequency_penalty: Some(0.25),
        presence_penalty: Some(0.1),
        reasoning_effort: Some("low".to_string()),
        extra_body: Some(extra),
        response_format: Some(ResponseFormat::JsonObject),
        ..Default::default()
    };

    let mut stream = model
        .generate_stream(req, CancellationToken::new())
        .await
        .unwrap();
    let mut text = String::new();
    let mut usage_total = 0u64;
    let mut finish_reason = None;
    while let Some(chunk) = stream.next().await {
        match chunk.unwrap() {
            ModelStreamChunk::TextDelta(t) => text.push_str(&t),
            ModelStreamChunk::Usage(u) => usage_total = u.total_tokens,
            ModelStreamChunk::FinishReason(fr) => finish_reason = Some(fr),
            _ => {}
        }
    }
    assert_eq!(text, "{\"ok\":true}");
    assert_eq!(usage_total, 20);
    assert_eq!(finish_reason.as_deref(), Some("stop"));

    // Verify #1 floats + #29: default non-strict tool schema did NOT mark optional `limit` as required
    let received = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&received[0].body).unwrap();
    assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 1e-5);
    assert!((body["frequency_penalty"].as_f64().unwrap() - 0.25).abs() < 1e-5);
    assert!((body["presence_penalty"].as_f64().unwrap() - 0.1).abs() < 1e-5);
    let required = body["tools"][0]["function"]["parameters"]["required"]
        .as_array()
        .unwrap();
    assert_eq!(required, &vec![json!("query")]);

    // Verify #29 helper: strip_null_optional_fields removes optional null keys
    let mut args = json!({"query": "rust", "limit": null, "nested": {"opt": null, "req": 1}});
    let schema = json!({
        "type": "object",
        "properties": {
            "query": { "type": "string" },
            "limit": { "type": "integer" },
            "nested": {
                "type": "object",
                "properties": { "opt": { "type": "string" }, "req": { "type": "integer" } },
                "required": ["req"]
            }
        },
        "required": ["query"]
    });
    strip_null_optional_fields(&mut args, &schema);
    assert!(args.get("limit").is_none());
    assert!(args["nested"].get("opt").is_none());
    assert_eq!(args["nested"]["req"], 1);
}

#[tokio::test]
async fn issue1_7_10_shared_http_client_no_redirect_and_per_tenant_api_keys() {
    let server = MockServer::start().await;

    // 302 redirect MUST NOT be followed by default client (#7)
    Mock::given(method("POST"))
        .and(path("/redirect/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "https://evil.example"))
        .mount(&server)
        .await;

    let no_redirect_model = OpenAiCompatModel::new(
        OpenAiCompatConfig::new(format!("{}/redirect", server.uri()), "m1").with_retry(
            RetryPolicy {
                max_retries: 0,
                base_delay_ms: 0,
                max_delay_ms: 0,
            },
        ),
    )
    .unwrap();
    let err = no_redirect_model
        .generate(ModelRequest {
            model_id: "m1".to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, RagoError::Provider { .. }));

    // Per-tenant ApiKeyResolver + shared reqwest::Client (#7 & #10)
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-for-tenant-alpha"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "alpha-ok"}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer key-for-tenant-beta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "beta-ok"}}]
        })))
        .mount(&server)
        .await;

    struct TenantKeyResolver;
    impl ApiKeyResolver for TenantKeyResolver {
        fn resolve_key(
            &self,
            ctx: Option<&RunContext>,
            _spec: &ModelSpec,
        ) -> Result<Option<Zeroizing<String>>, RagoError> {
            let tenant = ctx.map(|c| c.tenant_id.as_str()).unwrap_or("default");
            Ok(Some(Zeroizing::new(format!("key-for-{tenant}"))))
        }
    }

    let shared_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let registry = ProviderRegistry::new()
        .with_http_client(shared_client)
        .with_api_key_resolver(Arc::new(TenantKeyResolver));

    let spec = ModelSpec {
        provider: "openai-compat".to_string(),
        model_id: "qwen".to_string(),
        base_url: Some(server.uri()),
        ..Default::default()
    };

    let m_alpha = registry
        .resolve_model_for_context(&RunContext::new().with_tenant_id("tenant-alpha"), &spec)
        .unwrap();
    let m_beta = registry
        .resolve_model_for_context(&RunContext::new().with_tenant_id("tenant-beta"), &spec)
        .unwrap();

    let r_alpha = m_alpha
        .generate(ModelRequest {
            model_id: "qwen".to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .await
        .unwrap();
    let r_beta = m_beta
        .generate(ModelRequest {
            model_id: "qwen".to_string(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r_alpha.text, "alpha-ok");
    assert_eq!(r_beta.text, "beta-ok");
}

#[tokio::test]
async fn issue1_14_and_22_stream_idle_timeout_allows_long_steady_streams_and_detects_truncation() {
    // 1. Steady stream whose TOTAL duration (320ms) EXCEEDS stream_idle_timeout (150ms) MUST SUCCEED (#14)
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let _ = sock.write_all(header.as_bytes()).await;
            for part in ["A", "B", "C", "D"] {
                let frame =
                    format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{part}\"}}}}]}}\n\n");
                let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                let _ = sock.write_all(chunk.as_bytes()).await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let done = "data: [DONE]\n\n";
            let chunk = format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len());
            let _ = sock.write_all(chunk.as_bytes()).await;
        }
    });

    let model = OpenAiCompatModel::new(
        OpenAiCompatConfig::new(format!("http://{addr}"), "long-model")
            .with_stream_idle_timeout(Duration::from_millis(200)),
    )
    .unwrap();
    let mut stream = model
        .generate_stream(
            ModelRequest {
                model_id: "long-model".to_string(),
                messages: vec![Message::user("stream slowly")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut out = String::new();
    while let Some(item) = stream.next().await {
        if let ModelStreamChunk::TextDelta(t) = item.unwrap() {
            out.push_str(&t);
        }
    }
    assert_eq!(out, "ABCD");

    // 2. Truncated stream closing BEFORE [DONE] and WITHOUT finish_reason -> StreamInterrupted (#22)
    let trunc_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"Half\"}}]}\n\n"),
        )
        .mount(&trunc_srv)
        .await;
    let trunc_model =
        OpenAiCompatModel::new(OpenAiCompatConfig::new(trunc_srv.uri(), "m1")).unwrap();
    let mut stream = trunc_model
        .generate_stream(
            ModelRequest {
                model_id: "m1".to_string(),
                messages: vec![Message::user("hi")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut got_interrupted = false;
    while let Some(item) = stream.next().await {
        if let Err(RagoError::Provider {
            code: ProviderErrorCode::StreamInterrupted,
            ..
        }) = item
        {
            got_interrupted = true;
        }
    }
    assert!(
        got_interrupted,
        "truncated stream without [DONE] or finish_reason MUST return StreamInterrupted"
    );

    // 3. SSE error payload inside HTTP 200 stream MUST fail (#22)
    let err_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: {\"error\":{\"message\":\"context overflow\"}}\n\n"),
        )
        .mount(&err_srv)
        .await;
    let err_model = OpenAiCompatModel::new(OpenAiCompatConfig::new(err_srv.uri(), "m1")).unwrap();
    let mut stream = err_model
        .generate_stream(
            ModelRequest {
                model_id: "m1".to_string(),
                messages: vec![Message::user("hi")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let first = stream.next().await.unwrap();
    assert!(
        matches!(first, Err(RagoError::Provider { .. })),
        "SSE error payload must yield Provider error, got {first:?}"
    );
}
