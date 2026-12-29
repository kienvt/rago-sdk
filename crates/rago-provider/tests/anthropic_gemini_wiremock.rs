#![cfg(all(feature = "anthropic", feature = "gemini"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use futures::StreamExt;
use rago_core::{
    ContentPart, EmbeddingModel, Message, Model, ModelRequest, ModelStreamChunk, ToolDefinition,
};
use rago_provider::{
    AnthropicConfig, AnthropicMessagesModel, GeminiConfig, GeminiEmbeddingModel, GeminiModel,
    RetryPolicy,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn anthropic_messages_non_stream_sse_thinking_tools_and_error_scrubbing() {
    let server = MockServer::start().await;

    // 1. Non-stream generate with prompt caching + thinking + tool_use
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-ant-test"))
        .and(header("anthropic-version", "2023-06-01"))
        .and(body_string_contains("\"stream\":false"))
        .and(body_string_contains("cache_control"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "content": [
                { "type": "thinking", "thinking": "Kiểm tra Điều 18 Luật 134/2025/QH15." },
                { "type": "text", "text": "Đang tra cứu quy định." },
                { "type": "tool_use", "id": "tu_1", "name": "search_knowledge", "input": { "query": "Điều 18" } }
            ],
            "usage": { "input_tokens": 120, "output_tokens": 45, "cache_read_input_tokens": 80 }
        })))
        .mount(&server)
        .await;

    // 2. SSE streaming with thinking_delta + text_delta + tool_use input_json_delta
    let sse_body = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":20}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Suy luận bước 1\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Xin chào Việt Nam!\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_2\",\"name\":\"get_toc\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"doc_id\\\":\\\"law-134\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\"}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":30}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let cfg = AnthropicConfig::new("sk-ant-test", "claude-sonnet-test")
        .with_base_url(server.uri())
        .with_thinking_budget(2048)
        .with_retry(RetryPolicy {
            max_retries: 0,
            base_delay_ms: 0,
            max_delay_ms: 0,
        });
    let model = AnthropicMessagesModel::new(cfg).unwrap();

    let req = ModelRequest {
        model_id: "claude-sonnet-test".to_string(),
        instructions: Some("Bạn là trợ lý pháp chế.".to_string()),
        messages: vec![Message::user_with_parts(vec![
            ContentPart::Text {
                text: "Xem ảnh và tra Điều 18".to_string(),
            },
            ContentPart::Image {
                url: None,
                base64: Some("aGVsbG8=".to_string()),
                mime_type: "image/png".to_string(),
            },
        ])],
        tools: vec![ToolDefinition {
            name: "search_knowledge".to_string(),
            description: "Search KB".to_string(),
            parameters_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
            capabilities: vec![],
            default_taint: Default::default(),
        }],
        temperature: Some(0.2),
        max_output_tokens: Some(1024),
        structured_output: None,
        prompt_cache_key: None,
    };

    let resp = model.generate(req.clone()).await.unwrap();
    assert_eq!(
        resp.thinking.as_deref(),
        Some("Kiểm tra Điều 18 Luật 134/2025/QH15.")
    );
    assert_eq!(resp.text, "Đang tra cứu quy định.");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].name, "search_knowledge");
    assert_eq!(resp.usage.prompt_tokens, 120);
    assert_eq!(resp.usage.completion_tokens, 45);

    // Streaming
    let mut stream = model
        .generate_stream(req, CancellationToken::new())
        .await
        .unwrap();
    let mut saw_thinking = false;
    let mut saw_text = false;
    let mut saw_tool = false;
    let mut saw_usage = false;
    let mut saw_done = false;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            ModelStreamChunk::ThinkingDelta(t) if t.contains("Suy luận") => saw_thinking = true,
            ModelStreamChunk::TextDelta(t) if t.contains("Việt Nam") => saw_text = true,
            ModelStreamChunk::ToolCall(tc)
                if tc.call_id == "tu_2" && tc.arguments["doc_id"] == "law-134" =>
            {
                saw_tool = true
            }
            ModelStreamChunk::Usage(u) if u.completion_tokens == 30 => saw_usage = true,
            ModelStreamChunk::Done => saw_done = true,
            _ => {}
        }
    }
    assert!(saw_thinking && saw_text && saw_tool && saw_usage && saw_done);

    // Error scrubbing: never leak vendor name or raw body!
    let err_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_string("ANTHROPIC_SECRET_KEY_INVALID"))
        .mount(&err_srv)
        .await;
    let bad_model = AnthropicMessagesModel::new(
        AnthropicConfig::new("bad", "claude-x")
            .with_base_url(err_srv.uri())
            .with_retry(RetryPolicy {
                max_retries: 0,
                base_delay_ms: 0,
                max_delay_ms: 0,
            }),
    )
    .unwrap();
    let err = bad_model
        .generate(ModelRequest {
            model_id: "claude-x".to_string(),
            instructions: None,
            messages: vec![Message::user("hi")],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            structured_output: None,
            prompt_cache_key: None,
        })
        .await
        .unwrap_err();
    assert!(!err.to_string().to_lowercase().contains("anthropic"));
    assert!(!err.to_string().contains("ANTHROPIC_SECRET_KEY_INVALID"));
}

#[tokio::test]
async fn gemini_generate_stream_thinking_multimodal_and_embeddings_use_header_auth() {
    let server = MockServer::start().await;

    // 1. Non-stream generateContent (MUST pass x-goog-api-key header, NEVER query param!)
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-2.5-flash:generateContent"))
        .and(header("x-goog-api-key", "gem-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        { "text": "Phân tích nội bộ trước khi trả lời.", "thought": true },
                        { "text": "Thời hạn báo cáo sự cố là 72 giờ." },
                        { "functionCall": { "id": "fc_1", "name": "get_section", "args": { "section": "dieu-18" } } }
                    ]
                }
            }],
            "usageMetadata": { "promptTokenCount": 40, "candidatesTokenCount": 25 }
        })))
        .mount(&server)
        .await;

    // 2. SSE streamGenerateContent?alt=sse
    let sse_body = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Đang nghĩ...\",\"thought\":true}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Kết quả chuẩn xác.\"}]}}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":8}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "gem-secret-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    // 3. Batch Embeddings
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-embedding-001:batchEmbedContents",
        ))
        .and(header("x-goog-api-key", "gem-secret-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "embeddings": [
                { "values": [0.1, 0.2, 0.3] },
                { "values": [0.4, 0.5, 0.6] }
            ]
        })))
        .mount(&server)
        .await;

    let model = GeminiModel::new(
        GeminiConfig::new("gem-secret-key", "gemini-2.5-flash")
            .with_base_url(server.uri())
            .with_thinking_budget(1024),
    )
    .unwrap();

    let req = ModelRequest {
        model_id: "gemini-2.5-flash".to_string(),
        instructions: Some("Trợ lý pháp chế".to_string()),
        messages: vec![Message::user("Điều 18 quy định gì?")],
        tools: vec![],
        temperature: Some(0.1),
        max_output_tokens: Some(512),
        structured_output: None,
        prompt_cache_key: None,
    };

    let resp = model.generate(req.clone()).await.unwrap();
    assert_eq!(
        resp.thinking.as_deref(),
        Some("Phân tích nội bộ trước khi trả lời.")
    );
    assert!(resp.text.contains("72 giờ"));
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].name, "get_section");

    let mut stream = model
        .generate_stream(req, CancellationToken::new())
        .await
        .unwrap();
    let mut got_thought = false;
    let mut got_text = false;
    while let Some(chunk) = stream.next().await {
        match chunk.unwrap() {
            ModelStreamChunk::ThinkingDelta(t) if t.contains("Đang nghĩ") => got_thought = true,
            ModelStreamChunk::TextDelta(t) if t.contains("Kết quả chuẩn xác") => {
                got_text = true
            }
            _ => {}
        }
    }
    assert!(got_thought && got_text);

    let emb = GeminiEmbeddingModel::new("gem-secret-key", "gemini-embedding-001")
        .unwrap()
        .with_base_url(server.uri())
        .with_dimensions(3);
    let vecs = emb
        .embed(&["Luật AI".to_string(), "Nghị định 142".to_string()])
        .await
        .unwrap();
    assert_eq!(vecs.len(), 2);
    assert_eq!(vecs[0].len(), 3);
}
