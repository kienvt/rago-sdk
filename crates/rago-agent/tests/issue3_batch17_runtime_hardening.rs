#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use rago_agent::{Agent, ToolRegistry};
use rago_core::{
    AgentSpec, ComplianceDirective, ComplianceHook, ComplianceIncident, HookRegistry,
    KnowledgeRetriever, Member, MockModel, ModelResponse, NoOpAuditExporter, RagoError,
    RetrievedContext, RunContext, RunEvent, RunInput, RunOutput, TaintLevel, TokenUsage, Tool,
    ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_security::{AuditSink, CircuitBreaker, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;

struct SlowTool {
    name: String,
    delay: Duration,
    override_timeout: Option<Option<Duration>>,
}

#[async_trait]
impl Tool for SlowTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Sleeps for a configured duration".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    fn timeout_override(&self) -> Option<Option<Duration>> {
        self.override_timeout
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        tokio::time::sleep(self.delay).await;
        Ok(ToolOutput::ok("completed_after_delay"))
    }
}

#[tokio::test]
async fn i77_and_i78_cancel_aborts_inflight_tool_batch_and_timeout_override_exempts_delegation() {
    // 1. #77: Cancelling ctx while a 10s tool is running MUST return Cancelled immediately!
    let mut tools = ToolRegistry::new();
    tools.register(SlowTool {
        name: "hang_tool".to_string(),
        delay: Duration::from_secs(10),
        override_timeout: None,
    });
    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c1".to_string(),
            name: "hang_tool".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    let spec = AgentSpec::from_yaml_str(
        "id: t77\nname: T77\ninstructions: test\nmodel:\n  provider: mock\n  model_id: m1\nguardian:\n  enabled: false\n",
    )
    .unwrap();
    let agent = Agent::new(spec.clone(), model, tools, HookRegistry::new());
    let ctx = RunContext::new();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let err = agent
        .run(ctx, RunInput::new("run slow tool"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RagoError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "i77: cancel did not abort in-flight tool batch promptly ({:?})",
        started.elapsed()
    );

    // 2. #78: Tool with `timeout_override() == Some(None)` succeeds even if agent.tool_timeout is 40ms!
    let mut tools2 = ToolRegistry::new();
    tools2.register(SlowTool {
        name: "delegating_tool".to_string(),
        delay: Duration::from_millis(120),
        override_timeout: Some(None),
    });
    let model2 = Arc::new(MockModel::new("mock", "m1"));
    model2.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "c_del".to_string(),
            name: "delegating_tool".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model2.push_text("Delegation finished cleanly!");
    let agent2 = Agent::new(spec, model2, tools2, HookRegistry::new())
        .with_tool_timeout(Some(Duration::from_millis(40)));
    let out = agent2
        .run(RunContext::new(), RunInput::new("delegate"))
        .await
        .unwrap();
    assert_eq!(out.text, "Delegation finished cleanly!");
}

struct RefusingComplianceHook;

#[async_trait]
impl ComplianceHook for RefusingComplianceHook {
    async fn on_run_start(
        &self,
        _ctx: &RunContext,
        _spec: &AgentSpec,
    ) -> Result<ComplianceDirective, RagoError> {
        let mut d = ComplianceDirective::default();
        d.metadata.insert(
            "rago.gov_vn.strict_grounded_active".to_string(),
            "true".to_string(),
        );
        Ok(d)
    }

    async fn on_egress_finalize(
        &self,
        _ctx: &RunContext,
        mut output: RunOutput,
    ) -> Result<RunOutput, RagoError> {
        output.text = "REFUSED_UNGROUNDED".to_string();
        Ok(output)
    }

    async fn on_incident(&self, _incident: &ComplianceIncident) -> Result<(), RagoError> {
        Ok(())
    }
}

#[tokio::test]
async fn i81_strict_grounded_buffers_stream_until_post_turn_verification_passes() {
    let model = Arc::new(MockModel::new("mock", "m1"));
    model.push_text("HALLUCINATED_UNGROUNDED_ANSWER");

    let spec = AgentSpec::from_yaml_str(
        "id: g81\nname: G81\ninstructions: cite\nstrict_grounded: true\nmodel:\n  provider: mock\n  model_id: m1\nguardian:\n  enabled: false\n",
    )
    .unwrap();
    let hooks = HookRegistry::new().with_compliance(Arc::new(RefusingComplianceHook));
    let agent = Agent::new(spec, model, ToolRegistry::new(), hooks);

    let mut stream = agent
        .run_stream(RunContext::new(), RunInput::new("Tell me something"))
        .await
        .unwrap();
    let mut streamed_deltas = Vec::new();
    let mut final_text = String::new();
    while let Some(evt) = stream.next().await {
        match evt.unwrap() {
            RunEvent::TextDelta { text } => streamed_deltas.push(text),
            RunEvent::RunCompleted { output } => final_text = output.text,
            _ => {}
        }
    }
    let joined = streamed_deltas.concat();
    assert!(
        !joined.contains("HALLUCINATED_UNGROUNDED_ANSWER"),
        "i81: ungrounded text leaked into TextDelta stream before verification! got: {joined}"
    );
    assert_eq!(joined, "REFUSED_UNGROUNDED");
    assert_eq!(final_text, "REFUSED_UNGROUNDED");
}

struct FailingRetriever;

#[async_trait]
impl KnowledgeRetriever for FailingRetriever {
    async fn retrieve(
        &self,
        _ctx: &RunContext,
        _query: &str,
    ) -> Result<Vec<RetrievedContext>, RagoError> {
        Err(RagoError::Storage(
            "vector db temporarily unavailable".to_string(),
        ))
    }
}

struct SimpleTool {
    name: String,
    cap: ToolCapability,
}

#[async_trait]
impl Tool for SimpleTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Simple tool".to_string(),
            parameters_schema: json!({"type": "object"}),
            capabilities: vec![self.cap],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(
        &self,
        _ctx: &RunContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, RagoError> {
        Ok(ToolOutput::ok("ok"))
    }
}

#[tokio::test]
async fn i83_i84_i88_i90_final_overrun_denied_event_retriever_fail_open_and_soft_cb() {
    // 1. #83: allow_final_turn_overrun(true) returns final answer and marks rago.budget_exceeded!
    let model83 = Arc::new(MockModel::new("mock", "m1"));
    model83.push_response(ModelResponse {
        text: "Final streamed answer preserved!".to_string(),
        thinking: None,
        tool_calls: vec![],
        usage: TokenUsage {
            prompt_tokens: 900,
            completion_tokens: 500,
            total_tokens: 1400,
        },
    });
    let spec83 = AgentSpec::from_yaml_str(
        "id: b83\nname: B83\ninstructions: test\nmodel:\n  provider: mock\n  model_id: m1\nbudget:\n  max_tokens: 1000\nguardian:\n  enabled: false\n",
    )
    .unwrap();
    let agent83 = Agent::new(spec83, model83, ToolRegistry::new(), HookRegistry::new())
        .with_allow_final_turn_overrun(true);
    let out83 = agent83
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    assert_eq!(out83.text, "Final streamed answer preserved!");
    assert_eq!(
        out83.metadata.get("rago.budget_exceeded"),
        Some(&json!(true))
    );

    // 2. #84: Mixed [Deny, Ask] emits ToolCallCompleted(is_error=true) for denied tool BEFORE RunPaused!
    let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let policy = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "deny-shell"
capabilities = ["exec_shell"]
decision = "deny"
reason = "No shell"
[[rules]]
id = "ask-write"
capabilities = ["external_write"]
decision = "ask"
reason = "Confirm write"
"#,
    )
    .unwrap();
    let mut tools84 = ToolRegistry::new();
    tools84
        .register(SimpleTool {
            name: "run_sh".to_string(),
            cap: ToolCapability::ExecShell,
        })
        .register(SimpleTool {
            name: "write_ext".to_string(),
            cap: ToolCapability::ExternalWrite,
        });
    let model84 = Arc::new(MockModel::new("mock", "m1"));
    model84.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "c_deny".to_string(),
                name: "run_sh".to_string(),
                arguments: json!({}),
            },
            ToolCallRequest {
                call_id: "c_ask".to_string(),
                name: "write_ext".to_string(),
                arguments: json!({}),
            },
        ],
        usage: TokenUsage::default(),
    });
    let spec84 = AgentSpec::from_yaml_str(
        "id: b84\nname: B84\ninstructions: test\nmodel:\n  provider: mock\n  model_id: m1\nguardian:\n  enabled: false\n",
    )
    .unwrap();
    let agent84 = Agent::new(spec84.clone(), model84, tools84, HookRegistry::new())
        .with_storage(store.clone())
        .with_security(SecurityGuard::new(
            policy,
            AuditSink::new(Some(store), Arc::new(NoOpAuditExporter)),
        ));
    let mut s84 = agent84
        .run_stream(RunContext::new(), RunInput::new("do both"))
        .await
        .unwrap();
    let mut saw_denied_completed = false;
    let mut saw_paused = false;
    while let Some(evt) = s84.next().await {
        match evt.unwrap() {
            RunEvent::ToolCallCompleted {
                call_id,
                is_error: true,
                ..
            } if call_id == "c_deny" => saw_denied_completed = true,
            RunEvent::RunPaused { .. } => saw_paused = true,
            _ => {}
        }
    }
    assert!(
        saw_denied_completed && saw_paused,
        "i84: ToolCallCompleted for denied call must emit before RunPaused!"
    );

    // 3. #88: retriever_fail_open(true) continues when retriever fails, while default fails closed!
    let model88 = Arc::new(MockModel::new("mock", "m1"));
    model88.push_text("Answered without RAG.");
    let fail_closed = Agent::new(
        spec84.clone(),
        model88.clone(),
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_retriever(Arc::new(FailingRetriever));
    assert!(
        fail_closed
            .run(RunContext::new(), RunInput::new("hi"))
            .await
            .is_err()
    );

    let fail_open = Agent::new(
        spec84.clone(),
        model88,
        ToolRegistry::new(),
        HookRegistry::new(),
    )
    .with_retriever(Arc::new(FailingRetriever))
    .with_retriever_fail_open(true);
    let out88 = fail_open
        .run(RunContext::new(), RunInput::new("hi"))
        .await
        .unwrap();
    assert_eq!(out88.text, "Answered without RAG.");

    // 4. #90: Polling tool `job_status` is exempt by default; soft identical mode recovers instead of crashing!
    let cb = CircuitBreaker::new(1, 5).with_soft_identical_mode(true);
    let mut tools90 = ToolRegistry::new();
    tools90
        .register(SimpleTool {
            name: "job_status".to_string(),
            cap: ToolCapability::ReadFs,
        })
        .register(SimpleTool {
            name: "search".to_string(),
            cap: ToolCapability::ReadFs,
        });
    let model90 = Arc::new(MockModel::new("mock", "m1"));
    // Repeat job_status 3 times (exempt!) + repeat search twice (2nd triggers soft corrective error!) -> recover!
    for i in 0..3 {
        model90.push_response(ModelResponse {
            text: String::new(),
            thinking: None,
            tool_calls: vec![ToolCallRequest {
                call_id: format!("js_{i}"),
                name: "job_status".to_string(),
                arguments: json!({"id": "1"}),
            }],
            usage: TokenUsage::default(),
        });
    }
    for i in 0..2 {
        model90.push_response(ModelResponse {
            text: String::new(),
            thinking: None,
            tool_calls: vec![ToolCallRequest {
                call_id: format!("sr_{i}"),
                name: "search".to_string(),
                arguments: json!({"q": "same"}),
            }],
            usage: TokenUsage::default(),
        });
    }
    model90.push_text("Recovered after circuit breaker guidance!");
    let agent90 = Agent::new(spec84, model90, tools90, HookRegistry::new()).with_security(
        SecurityGuard::new(PolicyGate::allow_all(), AuditSink::default()).with_circuit_breaker(cb),
    );
    let out90 = agent90
        .run(RunContext::new(), RunInput::new("poll and search"))
        .await
        .unwrap();
    assert_eq!(out90.text, "Recovered after circuit breaker guidance!");
}

#[tokio::test]
async fn i99_i106_i107_i109_agent_self_corrects_malformed_args_and_preserves_thinking_signature() {
    use rago_core::{ContentPart, MALFORMED_TOOL_ARGS_KEY, ModelStreamChunk};

    let model = Arc::new(MockModel::new("mock", "m1"));
    // Turn 1: stream thinking + signature + malformed tool args sentinel!
    model.push_stream(vec![
        ModelStreamChunk::ThinkingDelta("Planning call...".to_string()),
        ModelStreamChunk::ThinkingSignature("CRYPTO_SIG_106_107".to_string()),
        ModelStreamChunk::ToolCall(ToolCallRequest {
            call_id: "c_malformed".to_string(),
            name: "search".to_string(),
            arguments: json!({ MALFORMED_TOOL_ARGS_KEY: "unexpected EOF in JSON" }),
        }),
        ModelStreamChunk::Done,
    ]);
    // Turn 2: model sees corrective error & produces valid final text!
    model.push_text("Self-corrected cleanly!");

    let mut tools = ToolRegistry::new();
    tools.register(SimpleTool {
        name: "search".to_string(),
        cap: ToolCapability::ReadFs,
    });
    let spec = AgentSpec::from_yaml_str(
        "id: b18\nname: B18\ninstructions: test\nmodel:\n  provider: mock\n  model_id: m1\nguardian:\n  enabled: false\n",
    )
    .unwrap();
    let agent = Agent::new(spec, model.clone(), tools, HookRegistry::new());
    let out = agent
        .run(RunContext::new(), RunInput::new("search please"))
        .await
        .unwrap();
    assert_eq!(out.text, "Self-corrected cleanly!");

    // Verify Turn 2 request preserved `ContentPart::Thinking { signature: Some("CRYPTO_SIG_106_107") }`
    // AND sent an error `ToolResult` containing "unexpected EOF in JSON"!
    let reqs = model.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let has_sig = reqs[1].messages.iter().any(|m| {
        m.content.iter().any(|p| {
            matches!(
                p,
                ContentPart::Thinking { signature: Some(s), .. } if s == "CRYPTO_SIG_106_107"
            )
        })
    });
    assert!(
        has_sig,
        "i106/i107: thinking signature must be preserved on assistant turn!"
    );
    let has_err_result = reqs[1].messages.iter().any(|m| {
        m.content.iter().any(|p| {
            matches!(
                p,
                ContentPart::ToolResult { call_id, output, is_error: true }
                    if call_id == "c_malformed" && output.contains("unexpected EOF in JSON")
            )
        })
    });
    assert!(
        has_err_result,
        "i99/i109: malformed tool args must yield corrective error ToolResult!"
    );
}
