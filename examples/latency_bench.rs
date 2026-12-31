//! Measures what the SDK itself costs per run. See `docs/PERFORMANCE.md`.
//!
//! ```bash
//! cargo run --release -p rago-examples --bin latency_bench
//! # Also measure the time to the first token against a real OpenAI-compatible server:
//! BENCH_BASE_URL=http://127.0.0.1:8000/v1 BENCH_MODEL=my-model BENCH_API_KEY=… \
//!   cargo run --release -p rago-examples --bin latency_bench
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use rago::{
    Agent, AgentSpec, GuardianConfig, HookRegistry, InMemoryStore, Member, Message, Model,
    ModelRequest, ModelResponse, ModelStreamChunk, RagoError, RunContext, RunEvent, RunInput,
    SqliteStore, Storage, ToolRegistry,
};
use tokio_util::sync::CancellationToken;

type Error = Box<dyn std::error::Error>;

type Setup = (
    &'static str,
    Option<GuardianConfig>,
    Option<Arc<dyn Storage>>,
);

const ANSWER_WORDS: usize = 60;

/// Answers at once, so that everything measured is the SDK's own work.
struct InstantModel;

#[async_trait]
impl Model for InstantModel {
    fn provider_id(&self) -> &str {
        "bench"
    }
    fn model_id(&self) -> &str {
        "instant"
    }
    async fn generate(&self, _: ModelRequest) -> Result<ModelResponse, RagoError> {
        Err(RagoError::Internal(
            "the benchmark only streams".to_string(),
        ))
    }
    async fn generate_stream(
        &self,
        _: ModelRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError> {
        let words = (0..ANSWER_WORDS).map(|n| Ok(ModelStreamChunk::TextDelta(format!("từ{n} "))));
        Ok(futures::stream::iter(words.chain([Ok(ModelStreamChunk::Done)])).boxed())
    }
}

fn instructions() -> String {
    let rules: String = (1..=60)
        .map(|n| {
            format!("Quy định {n}: khi khách hỏi về dịch vụ {n} thì trả lời ngắn gọn, lịch sự. ")
        })
        .collect();
    format!("Bạn là nhân viên hỗ trợ khách hàng. Trả lời trong một câu. {rules}")
}

fn history() -> Vec<Message> {
    (0..10)
        .flat_map(|n| {
            [
                Message::user(format!("Tôi muốn hỏi về dịch vụ số {n}, thủ tục thế nào?")),
                Message::assistant(format!(
                    "Dịch vụ {n} vẫn hoạt động, anh chị mang giấy tờ tới quầy là được."
                )),
            ]
        })
        .collect()
}

/// Runs one question and returns the time to the first text and to the end.
async fn measure(agent: &Agent, session: &str) -> Result<(Duration, Duration), RagoError> {
    let started = Instant::now();
    let ctx = RunContext::new().with_session_id(session);
    let input = RunInput::new("Vậy bây giờ tôi cần làm gì tiếp theo?").with_history(history());
    let mut stream = agent.run_stream(ctx, input).await?;
    let mut first = None;
    while let Some(event) = stream.next().await {
        if matches!(event?, RunEvent::TextDelta { .. }) && first.is_none() {
            first = Some(started.elapsed());
        }
    }
    let total = started.elapsed();
    Ok((first.unwrap_or(total), total))
}

fn percentile(samples: &mut [Duration], percent: usize) -> f64 {
    samples.sort_unstable();
    let idx = (samples.len() * percent / 100).min(samples.len() - 1);
    samples[idx].as_secs_f64() * 1_000.0
}

fn agent(
    spec: &AgentSpec,
    model: Arc<dyn Model>,
    guardian: Option<GuardianConfig>,
    storage: Option<Arc<dyn Storage>>,
) -> Agent {
    let agent = Agent::new(
        spec.clone(),
        model,
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_guardian_config(guardian);
    match storage {
        Some(storage) => agent.with_storage(storage),
        None => agent,
    }
}

fn no_holdback() -> GuardianConfig {
    GuardianConfig {
        holdback_bytes: 0,
        ..GuardianConfig::default()
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let mut spec = AgentSpec {
        id: "bench".to_string(),
        name: "bench".to_string(),
        instructions: instructions(),
        ..AgentSpec::default()
    };
    spec.model.provider = "bench".to_string();
    spec.model.model_id = "instant".to_string();
    spec.budget.max_tokens = 0;

    let dir = tempfile::tempdir()?;
    let sqlite = Arc::new(SqliteStore::connect_file(dir.path().join("bench.db")).await?);
    let setups: Vec<Setup> = vec![
        ("no guardian, no storage", None, None),
        ("guardian", Some(GuardianConfig::default()), None),
        (
            "guardian, in-memory storage",
            Some(GuardianConfig::default()),
            Some(Arc::new(InMemoryStore::new())),
        ),
        (
            "guardian, SQLite file",
            Some(GuardianConfig::default()),
            Some(sqlite),
        ),
    ];

    println!("SDK overhead with an instant model ({ANSWER_WORDS} chunks per answer)\n");
    println!("| setup | one run, p50 | one run, p95 | runs/s, 64 at a time |");
    println!("|---|---|---|---|");
    for (name, guardian, storage) in setups {
        let agent = Arc::new(agent(&spec, Arc::new(InstantModel), guardian, storage));
        for n in 0..20 {
            measure(&agent, &format!("warm-{n}")).await?;
        }
        let mut totals = Vec::new();
        for n in 0..300 {
            totals.push(measure(&agent, &format!("one-{n}")).await?.1);
        }
        let started = Instant::now();
        let runs = 2_000usize;
        let results: Vec<Result<_, RagoError>> = futures::stream::iter(0..runs)
            .map(|n| {
                let agent = Arc::clone(&agent);
                tokio::spawn(async move { measure(&agent, &format!("many-{n}")).await })
            })
            .buffer_unordered(64)
            .map(|joined| joined.unwrap_or_else(|e| Err(RagoError::Internal(e.to_string()))))
            .collect()
            .await;
        for result in results {
            result?;
        }
        println!(
            "| {name} | {:.2} ms | {:.2} ms | {:.0} |",
            percentile(&mut totals, 50),
            percentile(&mut totals, 95),
            runs as f64 / started.elapsed().as_secs_f64()
        );
    }

    if let Ok(base_url) = std::env::var("BENCH_BASE_URL") {
        real_model(spec, base_url).await?;
    }
    Ok(())
}

async fn first_token(model: &dyn Model, req: ModelRequest) -> Result<Duration, RagoError> {
    let started = Instant::now();
    let mut stream = model.generate_stream(req, CancellationToken::new()).await?;
    let mut first = None;
    while let Some(chunk) = stream.next().await {
        if matches!(chunk?, ModelStreamChunk::TextDelta(_)) && first.is_none() {
            first = Some(started.elapsed());
        }
    }
    Ok(first.unwrap_or_else(|| started.elapsed()))
}

async fn real_model(mut spec: AgentSpec, base_url: String) -> Result<(), Error> {
    spec.model.provider = "openai-compat".to_string();
    spec.model.base_url = Some(base_url);
    spec.model.model_id = std::env::var("BENCH_MODEL")?;
    spec.model.api_key = std::env::var("BENCH_API_KEY").ok();
    spec.model.max_output_tokens = Some(80);
    spec.model.temperature = Some(0.2);
    spec.model.exact_endpoint_url = std::env::var("BENCH_EXACT_URL").is_ok();
    if let Ok(extra) = std::env::var("BENCH_EXTRA_BODY") {
        spec.model.extra_body = Some(serde_json::from_str(&extra)?);
    }
    let model = rago::ProviderRegistry::new().resolve_model(&spec.model)?;

    let mut messages = history();
    messages.push(Message::user("Vậy bây giờ tôi cần làm gì tiếp theo?"));
    let direct = ModelRequest {
        model_id: spec.model.model_id.clone(),
        instructions: Some(spec.instructions.clone()),
        messages,
        max_output_tokens: spec.model.max_output_tokens,
        temperature: spec.model.temperature,
        extra_body: spec.model.extra_body.clone(),
        ..ModelRequest::default()
    };
    let agents = [
        (
            "agent, no guardian",
            agent(&spec, model.clone(), None, None),
        ),
        (
            "agent, guardian (default)",
            agent(&spec, model.clone(), Some(GuardianConfig::default()), None),
        ),
        (
            "agent, guardian, holdback_bytes = 0",
            agent(&spec, model.clone(), Some(no_holdback()), None),
        ),
    ];

    println!("\nTime to the first text from the real model\n");
    println!("| setup | p50 | fastest | slowest |");
    println!("|---|---|---|---|");
    let mut samples: Vec<Vec<Duration>> = vec![Vec::new(); agents.len() + 1];
    // Setups take turns, so that a slow moment of the server hits all of them alike. Each one runs
    // twice in a row and only the second run counts: the first puts its prompt into the server's
    // cache, which another setup may have pushed out.
    for _ in 0..10 {
        for (idx, samples) in samples.iter_mut().enumerate() {
            let mut last = Duration::ZERO;
            for _ in 0..2 {
                last = match idx.checked_sub(1) {
                    Some(idx) => measure(&agents[idx].1, "real").await?.0,
                    None => first_token(model.as_ref(), direct.clone()).await?,
                };
            }
            samples.push(last);
        }
    }
    let names = std::iter::once("model driver only").chain(agents.iter().map(|(name, _)| *name));
    for (name, samples) in names.zip(&mut samples) {
        println!(
            "| {name} | {:.0} ms | {:.0} ms | {:.0} ms |",
            percentile(samples, 50),
            percentile(samples, 0),
            percentile(samples, 100)
        );
    }
    Ok(())
}
