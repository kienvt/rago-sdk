#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use rago_agent::{AgentFactory, SlidingWindowCompactor, ToolRegistry};
use rago_core::{
    HookRegistry, Member, MockModel, ModelResponse, ModelStreamChunk, RagoError, RunContext,
    RunEvent, RunInput, TokenUsage, ToolCallRequest,
};
use rago_macros::tool;
use rago_provider::ProviderRegistry;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

/// Multiply two integers.
#[tool(capability = "read_fs")]
async fn multiply(a: i64, b: i64) -> Result<String, RagoError> {
    Ok((a * b).to_string())
}

static CONCURRENT_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static MAX_CONCURRENT_SEEN: AtomicUsize = AtomicUsize::new(0);

/// Simulate an async I/O tool to verify parallel execution via join_all.
#[tool]
async fn slow_lookup(label: String) -> Result<String, RagoError> {
    let now = CONCURRENT_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
    MAX_CONCURRENT_SEEN.fetch_max(now, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(80)).await;
    CONCURRENT_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    Ok(format!("result:{label}"))
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct LegalSummary {
    title: String,
    risk_score: u8,
}

#[tokio::test]
async fn agent_factory_loads_yaml_streams_vietnamese_and_executes_tools_in_parallel() {
    let config_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../configs/agent.example.yaml");

    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    // Turn 1: model requests 2 slow_lookup calls + 1 multiply call in the same turn.
    mock.push_stream(vec![
        ModelStreamChunk::TextDelta("Đang tra cứu song song... ".to_string()),
        ModelStreamChunk::ToolCall(ToolCallRequest {
            call_id: "c1".to_string(),
            name: "slow_lookup".to_string(),
            arguments: json!({"label": "A"}),
        }),
        ModelStreamChunk::ToolCall(ToolCallRequest {
            call_id: "c2".to_string(),
            name: "slow_lookup".to_string(),
            arguments: json!({"label": "B"}),
        }),
        ModelStreamChunk::ToolCall(ToolCallRequest {
            call_id: "c3".to_string(),
            name: "multiply".to_string(),
            arguments: json!({"a": 6, "b": 7}),
        }),
        ModelStreamChunk::Usage(TokenUsage {
            prompt_tokens: 20,
            completion_tokens: 15,
            total_tokens: 35,
        }),
        ModelStreamChunk::Done,
    ]);
    // Turn 2: model returns final Vietnamese answer in chunks.
    mock.push_stream(vec![
        ModelStreamChunk::TextDelta("Kết quả: ".to_string()),
        ModelStreamChunk::TextDelta("42 (đã tra cứu A và B) 🚀".to_string()),
        ModelStreamChunk::Usage(TokenUsage {
            prompt_tokens: 40,
            completion_tokens: 12,
            total_tokens: 52,
        }),
        ModelStreamChunk::Done,
    ]);

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock.clone());

    let mut tools = ToolRegistry::new();
    tools.register(Multiply).register(SlowLookup);

    let agent =
        AgentFactory::from_yaml_file(&config_path, &providers, tools, HookRegistry::new()).unwrap();

    CONCURRENT_ACTIVE.store(0, Ordering::SeqCst);
    MAX_CONCURRENT_SEEN.store(0, Ordering::SeqCst);
    let started = Instant::now();

    let mut stream = agent
        .run_stream(
            RunContext::new(),
            RunInput::new("Hãy tra cứu A, B và tính 6 * 7"),
        )
        .await
        .unwrap();

    let mut streamed_text = String::new();
    let mut tool_completed = 0usize;
    let mut final_output = None;

    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::TextDelta { text } => streamed_text.push_str(&text),
            RunEvent::ToolCallCompleted { is_error, .. } => {
                assert!(!is_error);
                tool_completed += 1;
            }
            RunEvent::RunCompleted { output } => final_output = Some(output),
            _ => {}
        }
    }

    let elapsed = started.elapsed();
    assert_eq!(tool_completed, 3);
    assert!(
        MAX_CONCURRENT_SEEN.load(Ordering::SeqCst) >= 2,
        "expected parallel tool execution, max concurrent was {}",
        MAX_CONCURRENT_SEEN.load(Ordering::SeqCst)
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "parallel calls took too long: {elapsed:?}"
    );
    assert!(streamed_text.contains("Kết quả: 42"));

    let out = final_output.unwrap();
    assert_eq!(out.turns, 2);
    assert_eq!(out.usage.total_tokens, 87);
    assert_eq!(out.text, "Kết quả: 42 (đã tra cứu A và B) 🚀");
}

#[tokio::test]
async fn agent_run_typed_deserializes_structured_output() {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    mock.push_text(r#"{"title":"Luật Trí tuệ nhân tạo","risk_score":3}"#);

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock.clone());

    let yaml = r#"
id: typed-agent
name: Typed Agent
instructions: Return structured JSON.
model:
  provider: openai
  model_id: gpt-5-mini
"#;
    let agent =
        AgentFactory::from_yaml_str(yaml, &providers, ToolRegistry::new(), HookRegistry::new())
            .unwrap();

    let parsed: LegalSummary = agent
        .run_typed(RunContext::new(), RunInput::new("Tóm tắt"))
        .await
        .unwrap();

    assert_eq!(
        parsed,
        LegalSummary {
            title: "Luật Trí tuệ nhân tạo".to_string(),
            risk_score: 3,
        }
    );

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].structured_output.is_some());
}

#[tokio::test]
async fn agent_enforces_max_turns_budget_and_compaction() {
    let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
    for i in 0..3 {
        mock.push_response(ModelResponse {
            thinking: None,
            text: String::new(),
            tool_calls: vec![ToolCallRequest {
                call_id: format!("loop_{i}"),
                name: "multiply".to_string(),
                arguments: json!({"a": i, "b": 2}),
            }],
            usage: TokenUsage {
                prompt_tokens: 5,
                completion_tokens: 5,
                total_tokens: 10,
            },
        });
    }

    let mut providers = ProviderRegistry::new();
    providers.register_model("openai", mock);

    let mut tools = ToolRegistry::new();
    tools.register(Multiply);

    let yaml = r#"
id: loop-agent
name: Loop Agent
instructions: Test budget.
model:
  provider: openai
  model_id: gpt-5-mini
budget:
  max_turns: 2
  max_tokens: 1000
"#;
    let agent = AgentFactory::from_yaml_str(yaml, &providers, tools, HookRegistry::new())
        .unwrap()
        .with_compactor(Arc::new(SlidingWindowCompactor::new(50, 2)));

    let err = agent
        .run(RunContext::new(), RunInput::new("loop forever"))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("max_turns"),
        "expected max_turns error, got: {err}"
    );
}
