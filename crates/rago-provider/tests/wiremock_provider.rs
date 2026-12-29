#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(feature = "openai")]
mod openai_tests {
    use futures::StreamExt;
    use rago_core::{
        EmbeddingModel, Message, Model, ModelRequest, ModelStreamChunk, ProviderErrorCode,
        RagoError, StructuredOutputSpec, ToolDefinition,
    };
    use rago_provider::{OpenAiConfig, OpenAiEmbeddingModel, OpenAiResponsesModel, RetryPolicy};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn responses_non_stream_text_and_tool_calls_with_strict_schema() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "gpt-5-mini",
                "stream": false,
                "prompt_cache_key": "rago:default:calc_agent",
                "tools": [{
                    "type": "function",
                    "name": "calc",
                    "strict": true,
                    "parameters": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["a", "b"]
                    }
                }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp_1",
                "output": [
                    {
                        "type": "message",
                        "content": [{ "type": "output_text", "text": "Đang tính toán..." }]
                    },
                    {
                        "type": "function_call",
                        "call_id": "call_01",
                        "name": "calc",
                        "arguments": "{\"a\":10,\"b\":32}"
                    }
                ],
                "usage": {
                    "input_tokens": 25,
                    "output_tokens": 15,
                    "total_tokens": 40
                }
            })))
            .mount(&server)
            .await;

        let model = OpenAiResponsesModel::new(
            OpenAiConfig::new("test-key", "gpt-5-mini").with_base_url(server.uri()),
        )
        .unwrap();

        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            instructions: Some("System prompt".to_string()),
            messages: vec![Message::user("Tính 10 + 32")],
            tools: vec![ToolDefinition {
                name: "calc".to_string(),
                description: "Add two numbers".to_string(),
                parameters_schema: json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {
                        "a": { "type": "integer" },
                        "b": { "type": "integer" }
                    },
                    "required": ["a"]
                }),
                capabilities: vec![],
                default_taint: rago_core::TaintLevel::Trusted,
            }],
            temperature: Some(0.1),
            max_output_tokens: Some(256),
            structured_output: None,
            prompt_cache_key: Some("rago:default:calc_agent".to_string()),
        };

        let resp = model.generate(req).await.unwrap();
        assert_eq!(resp.text, "Đang tính toán...");
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].call_id, "call_01");
        assert_eq!(resp.tool_calls[0].name, "calc");
        assert_eq!(resp.tool_calls[0].arguments, json!({"a": 10, "b": 32}));
        assert_eq!(resp.usage.total_tokens, 40);
    }

    #[tokio::test]
    async fn responses_sse_streaming_vietnamese_and_function_call() {
        let server = MockServer::start().await;

        let sse_body = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Xin chào \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Việt Nam 🇻🇳\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_vn\",\"name\":\"lookup\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"q\\\":\"}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"\\\"Luật AI\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_vn\",\"name\":\"lookup\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":22,\"total_tokens\":33}}}\n\n"
        );

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let model = OpenAiResponsesModel::new(
            OpenAiConfig::new("test-key", "gpt-5-mini").with_base_url(server.uri()),
        )
        .unwrap();

        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            instructions: None,
            messages: vec![Message::user("Chào")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        };

        let mut stream = model
            .generate_stream(req, CancellationToken::new())
            .await
            .unwrap();

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut total_tokens = 0;
        let mut saw_done = false;

        while let Some(item) = stream.next().await {
            match item.unwrap() {
                ModelStreamChunk::ThinkingDelta(_) => {}
                ModelStreamChunk::TextDelta(d) => text.push_str(&d),
                ModelStreamChunk::ToolCall(tc) => calls.push(tc),
                ModelStreamChunk::Usage(u) => total_tokens = u.total_tokens,
                ModelStreamChunk::Done => saw_done = true,
            }
        }

        assert_eq!(text, "Xin chào Việt Nam 🇻🇳");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "lookup");
        assert_eq!(calls[0].arguments, json!({"q": "Luật AI"}));
        assert_eq!(total_tokens, 33);
        assert!(saw_done);
    }

    #[tokio::test]
    async fn responses_structured_output_uses_text_format() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(body_partial_json(json!({
                "text": {
                    "format": {
                        "type": "json_schema",
                        "name": "Answer",
                        "strict": true,
                        "schema": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["score", "summary"]
                        }
                    }
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "output": [{
                    "type": "message",
                    "content": [{ "type": "output_text", "text": "{\"score\":95,\"summary\":\"Tốt\"}" }]
                }]
            })))
            .mount(&server)
            .await;

        let model = OpenAiResponsesModel::new(
            OpenAiConfig::new("test-key", "gpt-5-mini").with_base_url(server.uri()),
        )
        .unwrap();

        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            instructions: None,
            messages: vec![Message::user("Đánh giá")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: Some(StructuredOutputSpec {
                name: "Answer".to_string(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "score": { "type": "integer" },
                        "summary": { "type": "string" }
                    },
                    "required": ["score"]
                }),
                strict: true,
            }),
            prompt_cache_key: None,
        };

        let resp = model.generate(req).await.unwrap();
        assert_eq!(resp.text, "{\"score\":95,\"summary\":\"Tốt\"}");
    }

    #[tokio::test]
    async fn retries_on_429_and_succeeds() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limit openai gpt-5"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "output": [{
                    "type": "message",
                    "content": [{ "type": "output_text", "text": "Recovered!" }]
                }]
            })))
            .mount(&server)
            .await;

        let cfg = OpenAiConfig::new("test-key", "gpt-5-mini")
            .with_base_url(server.uri())
            .with_retry(RetryPolicy {
                max_retries: 2,
                base_delay_ms: 10,
                max_delay_ms: 20,
            });
        let model = OpenAiResponsesModel::new(cfg).unwrap();

        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            instructions: None,
            messages: vec![Message::user("ping")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        };

        let resp = model.generate(req).await.unwrap();
        assert_eq!(resp.text, "Recovered!");
    }

    #[tokio::test]
    async fn error_scrubber_strips_raw_vendor_body_and_headers() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(
                ResponseTemplate::new(500)
                    .insert_header("x-request-id", "req_secret_999")
                    .insert_header("openai-organization", "org-secret")
                    .set_body_string(
                        "OpenAI internal error on gpt-5-turbo with key sk-secret-123456",
                    ),
            )
            .mount(&server)
            .await;

        let cfg = OpenAiConfig::new("test-key", "gpt-5-mini")
            .with_base_url(server.uri())
            .with_retry(RetryPolicy {
                max_retries: 0,
                base_delay_ms: 0,
                max_delay_ms: 0,
            });
        let model = OpenAiResponsesModel::new(cfg).unwrap();

        let req = ModelRequest {
            model_id: "gpt-5-mini".to_string(),
            instructions: None,
            messages: vec![Message::user("fail")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        };

        let err = model.generate(req).await.unwrap_err();
        assert!(matches!(
            err,
            RagoError::Provider {
                code: ProviderErrorCode::UpstreamUnavailable,
                ..
            }
        ));
        let rendered = err.to_string();
        for forbidden in [
            "OpenAI",
            "gpt-5",
            "sk-secret",
            "req_secret_999",
            "org-secret",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "error display leaked '{forbidden}': {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn embeddings_endpoint_parses_vectors() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    { "index": 0, "embedding": [0.1, 0.2, 0.3] },
                    { "index": 1, "embedding": [0.4, 0.5, 0.6] }
                ]
            })))
            .mount(&server)
            .await;

        let embedder = OpenAiEmbeddingModel::new(
            OpenAiConfig::new("test-key", "text-embedding-3-small").with_base_url(server.uri()),
            Some(3),
        )
        .unwrap();

        let vecs = embedder
            .embed(&["Văn bản 1".to_string(), "Văn bản 2".to_string()])
            .await
            .unwrap();
        assert_eq!(vecs.len(), 2);
        assert_eq!(vecs[0].len(), 3);
    }
}

#[cfg(feature = "openai-compat")]
mod openai_compat_tests {
    use futures::StreamExt;
    use rago_core::{Message, Model, ModelRequest, ModelStreamChunk};
    use rago_provider::{OpenAiCompatConfig, OpenAiCompatModel};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn compat_chat_completions_non_stream_and_sse() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Phản hồi từ vLLM nội bộ"
                    }
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12 }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Chào \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Air-Gapped!\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let model =
            OpenAiCompatModel::new(OpenAiCompatConfig::new(server.uri(), "qwen-2.5-72b")).unwrap();

        let req = ModelRequest {
            model_id: "qwen-2.5-72b".to_string(),
            instructions: Some("Bạn là trợ lý nội bộ".to_string()),
            messages: vec![Message::user("Xin chào")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        };

        let resp = model.generate(req.clone()).await.unwrap();
        assert_eq!(resp.text, "Phản hồi từ vLLM nội bộ");
        assert_eq!(resp.usage.total_tokens, 12);

        let mut stream = model
            .generate_stream(req, CancellationToken::new())
            .await
            .unwrap();
        let mut collected = String::new();
        while let Some(chunk) = stream.next().await {
            if let ModelStreamChunk::TextDelta(t) = chunk.unwrap() {
                collected.push_str(&t);
            }
        }
        assert_eq!(collected, "Chào Air-Gapped!");
    }

    #[tokio::test]
    async fn compat_embedding_and_reasoning_and_multimodal_wiremock() {
        let server = MockServer::start().await;

        // 1. Embeddings endpoint with 429 retry -> 200 success
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [
                    { "index": 1, "embedding": [0.3, 0.4] },
                    { "index": 0, "embedding": [0.1, 0.2] }
                ]
            })))
            .mount(&server)
            .await;

        let retry = rago_provider::RetryPolicy {
            max_retries: 2,
            base_delay: std::time::Duration::from_millis(5),
            max_delay: std::time::Duration::from_millis(20),
        };
        let embedder = rago_provider::OpenAiCompatEmbeddingModel::new(
            OpenAiCompatConfig::new(format!("{}/v1", server.uri()), "bge-m3-vi")
                .with_api_key("local-key")
                .with_retry(retry),
        )
        .unwrap()
        .with_dimensions(2);

        let vecs = embedder
            .embed(&["Văn bản A".to_string(), "Văn bản B".to_string()])
            .await
            .unwrap();
        assert_eq!(vecs.len(), 2);
        assert_eq!(vecs[0], vec![0.1, 0.2]);
        assert_eq!(vecs[1], vec![0.3, 0.4]);

        // 2. Chat completions with image_url multimodal payload + reasoning_content SSE
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Đang soi ảnh...\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Đây là quyết định 120.\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;

        let model =
            OpenAiCompatModel::new(OpenAiCompatConfig::new(server.uri(), "deepseek-r1-local"))
                .unwrap();
        let req = ModelRequest {
            model_id: "deepseek-r1-local".to_string(),
            instructions: None,
            messages: vec![Message::user_with_parts(vec![
                rago_core::ContentPart::Text {
                    text: "Đọc ảnh".to_string(),
                },
                rago_core::ContentPart::Image {
                    url: None,
                    base64: Some("iVBORw0KGgo=".to_string()),
                    mime_type: "image/png".to_string(),
                },
            ])],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        };
        let mut stream = model
            .generate_stream(req, CancellationToken::new())
            .await
            .unwrap();
        let mut thinking = String::new();
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            match chunk.unwrap() {
                ModelStreamChunk::ThinkingDelta(t) => thinking.push_str(&t),
                ModelStreamChunk::TextDelta(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(thinking, "Đang soi ảnh...");
        assert_eq!(text, "Đây là quyết định 120.");
    }
}
