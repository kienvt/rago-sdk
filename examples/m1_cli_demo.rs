use std::io::{self, Write};
use std::sync::Arc;

use futures::StreamExt;
use rago::{
    AgentFactory, HookRegistry, Member, MockModel, ModelStreamChunk, ProviderRegistry, RagoError,
    RunContext, RunEvent, RunInput, TokenUsage, ToolCallRequest, ToolRegistry, tool,
};
use serde_json::json;

/// Cộng hai số nguyên 64-bit.
#[tool(capability = "read_fs")]
async fn add_integers(
    /// Số hạng thứ nhất.
    a: i64,
    /// Số hạng thứ hai.
    b: i64,
) -> Result<String, RagoError> {
    Ok((a + b).to_string())
}

/// Nhân hai số nguyên 64-bit.
#[tool(capability = "read_fs")]
async fn multiply_integers(
    /// Thừa số thứ nhất.
    a: i64,
    /// Thừa số thứ hai.
    b: i64,
) -> Result<String, RagoError> {
    Ok((a * b).to_string())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = "configs/agent.example.yaml".to_string();
    let mut prompt = "Tính (125 * 4) + 50 giúp tôi".to_string();
    let mut use_mock = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                config_path = args[i + 1].clone();
                i += 2;
            }
            "--prompt" if i + 1 < args.len() => {
                prompt = args[i + 1].clone();
                i += 2;
            }
            "--mock" => {
                use_mock = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let mut providers = ProviderRegistry::new();
    if use_mock {
        let mock = Arc::new(MockModel::new("openai", "gpt-5-mini"));
        mock.push_stream(vec![
            ModelStreamChunk::TextDelta("Để tôi tính bước nhân trước nhé...\n".to_string()),
            ModelStreamChunk::ToolCall(ToolCallRequest {
                call_id: "call_mul".to_string(),
                name: "multiply_integers".to_string(),
                arguments: json!({"a": 125, "b": 4}),
            }),
            ModelStreamChunk::Usage(TokenUsage {
                prompt_tokens: 32,
                completion_tokens: 18,
                total_tokens: 50,
            }),
            ModelStreamChunk::Done,
        ]);
        mock.push_stream(vec![
            ModelStreamChunk::ToolCall(ToolCallRequest {
                call_id: "call_add".to_string(),
                name: "add_integers".to_string(),
                arguments: json!({"a": 500, "b": 50}),
            }),
            ModelStreamChunk::Usage(TokenUsage {
                prompt_tokens: 55,
                completion_tokens: 12,
                total_tokens: 67,
            }),
            ModelStreamChunk::Done,
        ]);
        mock.push_stream(vec![
            ModelStreamChunk::TextDelta("Kết quả của ".to_string()),
            ModelStreamChunk::TextDelta("(125 * 4) + 50 ".to_string()),
            ModelStreamChunk::TextDelta("là **550** ✅".to_string()),
            ModelStreamChunk::Usage(TokenUsage {
                prompt_tokens: 70,
                completion_tokens: 16,
                total_tokens: 86,
            }),
            ModelStreamChunk::Done,
        ]);
        providers.register_model("openai", mock);
    }

    let mut tools = ToolRegistry::new();
    tools.register(AddIntegers).register(MultiplyIntegers);

    let agent = AgentFactory::from_yaml_file(&config_path, &providers, tools, HookRegistry::new())?;
    println!("=== Rago SDK M1 CLI Demo (Agent: {}) ===", agent.name());
    println!("Prompt: {prompt}\n");

    let mut stream = agent
        .run_stream(RunContext::new(), RunInput::new(prompt))
        .await?;

    while let Some(evt) = stream.next().await {
        match evt? {
            RunEvent::TextDelta { text } => {
                print!("{text}");
                io::stdout().flush()?;
            }
            RunEvent::ToolCallRequested {
                tool_name,
                args_redacted,
                ..
            } => {
                println!("\n[tool -> {tool_name}] args={args_redacted}");
            }
            RunEvent::ToolCallCompleted {
                tool_name,
                duration_ms,
                is_error,
                ..
            } => {
                println!("[tool <- {tool_name}] ok={} ({duration_ms}ms)", !is_error);
            }
            RunEvent::RunCompleted { output } => {
                println!(
                    "\n\n--- Done: turns={}, total_tokens={} ---",
                    output.turns, output.usage.total_tokens
                );
            }
            _ => {}
        }
    }

    Ok(())
}
