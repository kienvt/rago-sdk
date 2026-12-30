#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use rago_provider::parse_retry_after;
use reqwest::header::{HeaderMap, HeaderValue};

#[test]
fn retry_after_parses_seconds_and_caps_safely() {
    let mut h = HeaderMap::new();
    h.insert("retry-after", HeaderValue::from_static("3"));
    assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(3)));

    let mut huge = HeaderMap::new();
    huge.insert("retry-after", HeaderValue::from_static("99999"));
    assert_eq!(parse_retry_after(&huge), Some(Duration::from_secs(60)));

    let empty = HeaderMap::new();
    assert_eq!(parse_retry_after(&empty), None);
}

#[cfg(feature = "openai-compat")]
mod openai_compat_tests {
    use base64::Engine;
    use futures::StreamExt;
    use rago_core::{
        ContentPart, MALFORMED_TOOL_ARGS_KEY, Message, Model, ModelRequest, ModelStreamChunk,
    };
    use rago_provider::{OpenAiCompatConfig, OpenAiCompatModel, RetryPolicy};
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn i99_i100_i101_i102_openai_compat_malformed_args_usage_empty_assistant_and_file() {
        let server = MockServer::start().await;

        // 1. Streaming SSE with:
        //    - TWO cumulative usage chunks (50 -> 120): MUST emit ONLY final 120 (#100)!
        //    - Malformed JSON tool arguments `{"path":` : MUST emit sentinel ToolCall instead of aborting (#99)!
        let sse_body = concat!(
            "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_bad\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":20,\"total_tokens\":50}}\n\n",
            "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":40,\"total_tokens\":120}}\n\n",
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

        let model = OpenAiCompatModel::new(
            OpenAiCompatConfig::new(server.uri(), "local-qwen").with_retry(RetryPolicy {
                max_retries: 0,
                base_delay_ms: 1,
                max_delay_ms: 1,
            }),
        )
        .unwrap();

        // Include empty assistant message (#101) AND base64 text + PDF file attachments (#102)!
        let txt_b64 = base64::engine::general_purpose::STANDARD.encode("hello from attached csv");
        let pdf_b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.7");
        let req = ModelRequest {
            model_id: "local-qwen".to_string(),
            messages: vec![
                Message::user_with_parts(vec![
                    ContentPart::Text {
                        text: "Inspect files".to_string(),
                    },
                    ContentPart::File {
                        filename: "data.csv".to_string(),
                        mime_type: "text/csv".to_string(),
                        base64: Some(txt_b64),
                        url: None,
                    },
                    ContentPart::File {
                        filename: "doc.pdf".to_string(),
                        mime_type: "application/pdf".to_string(),
                        base64: Some(pdf_b64.clone()),
                        url: None,
                    },
                ]),
                Message::assistant_with_parts(vec![]),
            ],
            ..Default::default()
        };

        let mut stream = model
            .generate_stream(req, CancellationToken::new())
            .await
            .unwrap();
        let mut usages = Vec::new();
        let mut tool_calls = Vec::new();
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                ModelStreamChunk::Usage(u) => usages.push(u),
                ModelStreamChunk::ToolCall(tc) => tool_calls.push(tc),
                _ => {}
            }
        }

        // #100: Usage emitted ONCE with final cumulative total (120), NOT 50 + 120 = 170!
        assert_eq!(usages.len(), 1);
        assert_eq!(usages[0].total_tokens, 120);

        // #99: Malformed tool arguments emitted as recoverable sentinel instead of stream error!
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].call_id, "call_bad");
        assert!(
            tool_calls[0]
                .arguments
                .get(MALFORMED_TOOL_ARGS_KEY)
                .and_then(Value::as_str)
                .is_some(),
            "i99: expected malformed tool args sentinel, got: {:?}",
            tool_calls[0].arguments
        );

        // Inspect recorded HTTP request for #101 & #102!
        let reqs = server.received_requests().await.unwrap();
        let sent: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        let msgs = sent["messages"].as_array().unwrap();
        // #101: Empty assistant message MUST include `"content": ""`!
        let empty_assistant = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(empty_assistant["content"], json!(""));
        // #102: Text file decoded inline AND PDF file forwarded as OpenAI `file` block!
        let user_parts = msgs[0]["content"].as_array().unwrap();
        let serialized_parts = serde_json::to_string(user_parts).unwrap();
        assert!(serialized_parts.contains("hello from attached csv"));
        assert!(
            user_parts.iter().any(|p| p["type"] == "file"
                && p["file"]["filename"] == "doc.pdf"
                && p["file"]["file_data"]
                    .as_str()
                    .unwrap_or("")
                    .contains(&pdf_b64)),
            "i102: binary PDF payload must be forwarded in file block; got: {user_parts:?}"
        );
    }
}

#[cfg(feature = "gemini")]
mod gemini_tests {
    use futures::StreamExt;
    use rago_core::{
        ContentPart, Message, Model, ModelRequest, ModelStreamChunk, ProviderErrorCode, RagoError,
        ToolCallRequest,
    };
    use rago_provider::{GeminiConfig, GeminiModel, RetryPolicy};
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn i104_i105_i106_i111_gemini_truncation_unique_ids_thought_sig_and_fn_name() {
        let server = MockServer::start().await;

        // 1. #104: Truncated stream without `finishReason` MUST return StreamInterrupted!
        let truncated_sse =
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Partial\"}]}}]}\n\n";
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-trunc:streamGenerateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(truncated_sse),
            )
            .mount(&server)
            .await;

        let model_trunc = GeminiModel::new(
            GeminiConfig::new("fake-key", "gemini-trunc")
                .with_base_url(server.uri())
                .with_retry(RetryPolicy {
                    max_retries: 0,
                    base_delay_ms: 1,
                    max_delay_ms: 1,
                }),
        )
        .unwrap();
        let mut s = model_trunc
            .generate_stream(
                ModelRequest {
                    model_id: "gemini-trunc".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut saw_interrupted = false;
        while let Some(item) = s.next().await {
            if matches!(
                item,
                Err(RagoError::Provider {
                    code: ProviderErrorCode::StreamInterrupted,
                    ..
                })
            ) {
                saw_interrupted = true;
            }
        }
        assert!(
            saw_interrupted,
            "i104: Gemini stream ending without finishReason must emit StreamInterrupted!"
        );

        // 2. #105, #106, #111: Unique call_id (no id field), thoughtSignature capture + round-trip,
        //    and functionResponse.name mapped from call_id -> tool_name!
        let call_sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"get_weather\",\"args\":{\"city\":\"Hanoi\"}},\"thoughtSignature\":\"SIG_GEMINI_3_XYZ\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-2.5-pro:streamGenerateContent"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(call_sse),
            )
            .mount(&server)
            .await;

        let model = GeminiModel::new(
            GeminiConfig::new("fake-key", "gemini-2.5-pro").with_base_url(server.uri()),
        )
        .unwrap();

        let mut s1 = model
            .generate_stream(
                ModelRequest {
                    model_id: "gemini-2.5-pro".to_string(),
                    messages: vec![Message::user("Weather?")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut sigs = Vec::new();
        let mut calls1 = Vec::new();
        while let Some(item) = s1.next().await {
            match item.unwrap() {
                ModelStreamChunk::ThinkingSignature(sig) => sigs.push(sig),
                ModelStreamChunk::ToolCall(tc) => calls1.push(tc),
                _ => {}
            }
        }
        assert_eq!(sigs, vec!["SIG_GEMINI_3_XYZ".to_string()]);
        assert_eq!(calls1.len(), 1);
        let id1 = calls1[0].call_id.clone();

        // Second call generates a DISTINCT UUID call_id (#105) AND sends back thoughtSignature (#106)
        // AND maps functionResponse.name = "get_weather" (#111)!
        let mut s2 = model
            .generate_stream(
                ModelRequest {
                    model_id: "gemini-2.5-pro".to_string(),
                    messages: vec![
                        Message::user("Weather?"),
                        Message::assistant_with_parts(vec![
                            ContentPart::Thinking {
                                text: String::new(),
                                signature: Some("SIG_GEMINI_3_XYZ".to_string()),
                            },
                            ContentPart::ToolCall(ToolCallRequest {
                                call_id: id1.clone(),
                                name: "get_weather".to_string(),
                                arguments: json!({"city": "Hanoi"}),
                            }),
                        ]),
                        Message::tool_result(id1.clone(), "28C sunny", false),
                    ],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut calls2 = Vec::new();
        while let Some(item) = s2.next().await {
            if let ModelStreamChunk::ToolCall(tc) = item.unwrap() {
                calls2.push(tc);
            }
        }
        assert_ne!(
            id1, calls2[0].call_id,
            "i105: generated Gemini call IDs must be globally unique"
        );

        let reqs = server.received_requests().await.unwrap();
        let last_body: Value = serde_json::from_slice(&reqs.last().unwrap().body).unwrap();
        let contents = last_body["contents"].as_array().unwrap();
        // #106: model turn's functionCall part MUST carry thoughtSignature!
        assert_eq!(
            contents[1]["parts"][0]["thoughtSignature"],
            json!("SIG_GEMINI_3_XYZ"),
            "i106: Gemini thoughtSignature must round-trip onto functionCall part! body={last_body}"
        );
        // #111: tool response's functionResponse.name MUST be "get_weather", NOT call_id!
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"],
            json!("get_weather"),
            "i111: Gemini functionResponse.name must be resolved tool name! body={last_body}"
        );
    }
}

#[cfg(feature = "anthropic")]
mod anthropic_tests {
    use futures::StreamExt;
    use rago_core::{
        ContentPart, MALFORMED_TOOL_ARGS_KEY, Message, Model, ModelRequest, ModelStreamChunk,
        StructuredOutputSpec, ToolCallRequest,
    };
    use rago_provider::{AnthropicConfig, AnthropicMessagesModel};
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn i107_i108_i109_i110_and_adaptive_thinking_anthropic() {
        let server = MockServer::start().await;

        let sse_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_creation_input_tokens\":200,\"cache_read_input_tokens\":1000}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me think...\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"SIG_CLAUDE_ABC\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"calc\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":45}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let model = AnthropicMessagesModel::new(
            AnthropicConfig::new("fake-key", "claude-opus-4-7")
                .with_base_url(server.uri())
                .with_adaptive_thinking(),
        )
        .unwrap();

        let req = ModelRequest {
            model_id: "claude-opus-4-7".to_string(),
            temperature: Some(0.7), // MUST be suppressed when adaptive thinking is active!
            structured_output: Some(StructuredOutputSpec {
                name: "Summary".to_string(),
                schema: json!({
                    "type": "object",
                    "properties": { "answer": { "type": "string" } },
                    "required": ["answer"]
                }),
                strict: true,
            }),
            messages: vec![
                Message::user("Compute"),
                Message::assistant_with_parts(vec![
                    ContentPart::Thinking {
                        text: "Prev thinking".to_string(),
                        signature: Some("SIG_PREV".to_string()),
                    },
                    ContentPart::ToolCall(ToolCallRequest {
                        call_id: "t0".to_string(),
                        name: "calc".to_string(),
                        arguments: json!({"x": 1}),
                    }),
                ]),
                Message::tool_result("t0", "2", false),
            ],
            ..Default::default()
        };

        let mut stream = model
            .generate_stream(req, CancellationToken::new())
            .await
            .unwrap();
        let mut sigs = Vec::new();
        let mut calls = Vec::new();
        let mut usage = None;
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                ModelStreamChunk::ThinkingSignature(s) => sigs.push(s),
                ModelStreamChunk::ToolCall(tc) => calls.push(tc),
                ModelStreamChunk::Usage(u) => usage = Some(u),
                _ => {}
            }
        }

        // #107: Signature delta captured!
        assert_eq!(sigs, vec!["SIG_CLAUDE_ABC".to_string()]);

        // #108: Cache creation (200) + cache read (1000) + base input (50) = 1250 prompt tokens!
        let u = usage.unwrap();
        assert_eq!(u.prompt_tokens, 1250);
        assert_eq!(u.completion_tokens, 45);
        assert_eq!(u.total_tokens, 1295);

        // #109: Malformed input_json_delta emits sentinel instead of silently passing `{}`!
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0]
                .arguments
                .get(MALFORMED_TOOL_ARGS_KEY)
                .and_then(Value::as_str)
                .is_some(),
            "i109: malformed Anthropic input_json_delta must emit sentinel error!"
        );

        // Inspect outgoing payload for Opus 4.7 adaptive thinking + temperature guard + #110 output_config!
        let reqs = server.received_requests().await.unwrap();
        let sent: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(sent["thinking"], json!({"type": "adaptive"}));
        assert!(
            sent.get("temperature").is_none(),
            "Opus 4.7 adaptive thinking must suppress conflicting temperature!"
        );
        assert_eq!(
            sent["output_config"]["format"]["type"],
            json!("json_schema"),
            "i110: structured_output must map to Anthropic output_config.format!"
        );
        // #107: Verify prior thinking signature round-tripped!
        assert_eq!(
            sent["messages"][1]["content"][0]["signature"],
            json!("SIG_PREV")
        );
    }
}
