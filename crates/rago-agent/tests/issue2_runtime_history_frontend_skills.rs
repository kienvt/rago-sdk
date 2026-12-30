#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rago_agent::{Agent, AgentFactory, ToolRegistry, normalize_tool_history};
use rago_core::{
    AgentSpec, ContentPart, HookRegistry, Member, Message, MockModel, ModelResponse,
    NoOpAuditExporter, RagoError, Role, RunContext, RunInput, SkillCatalog, Storage, TaintLevel,
    TokenUsage, Tool, ToolCallRequest, ToolCapability, ToolDefinition, ToolOutput,
};
use rago_provider::ProviderRegistry;
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_storage::SqliteStore;
use serde_json::json;

/// Verifies OpenAI Chat Completions / Responses API structural invariant for tool messages:
/// - Every `Role::Tool` `ToolResult` matches a preceding pending `Assistant` `ToolCall` in the current tool group.
/// - No `Assistant` `ToolCall` is left without a corresponding `ToolResult` before a subsequent non-`Tool` message or end.
fn assert_valid_tool_message_sequence(messages: &[Message]) {
    let mut pending: HashSet<String> = HashSet::new();
    for (idx, msg) in messages.iter().enumerate() {
        match msg.role {
            Role::Tool => {
                assert!(
                    !msg.content.is_empty(),
                    "empty Role::Tool message at index {idx}"
                );
                for part in &msg.content {
                    if let ContentPart::ToolResult { call_id, .. } = part {
                        assert!(
                            pending.remove(call_id),
                            "orphaned or duplicate ToolResult '{call_id}' at index {idx}"
                        );
                    }
                }
            }
            Role::Assistant => {
                assert!(
                    pending.is_empty(),
                    "unresolved ToolCalls {pending:?} before Assistant message at index {idx}"
                );
                for part in &msg.content {
                    if let ContentPart::ToolCall(tc) = part {
                        pending.insert(tc.call_id.clone());
                    }
                }
            }
            _ => {
                assert!(
                    pending.is_empty(),
                    "unresolved ToolCalls {pending:?} before {:?} message at index {idx}",
                    msg.role
                );
            }
        }
    }
    assert!(
        pending.is_empty(),
        "unresolved trailing ToolCalls {pending:?} at end of message list"
    );
}

#[test]
fn i57_normalize_tool_history_valid_for_100_turns_cut_at_every_position() {
    let mut full_history = Vec::new();
    for turn in 0..100usize {
        full_history.push(Message::user(format!("Turn {turn} request")));
        let c1 = format!("call_{turn}_a");
        let c2 = format!("call_{turn}_b");
        full_history.push(Message::assistant_with_parts(vec![
            ContentPart::ToolCall(ToolCallRequest {
                call_id: c1.clone(),
                name: "lookup".to_string(),
                arguments: json!({"n": turn}),
            }),
            ContentPart::ToolCall(ToolCallRequest {
                call_id: c2.clone(),
                name: "calc".to_string(),
                arguments: json!({"n": turn}),
            }),
        ]));
        full_history.push(Message::tool_result(c1, format!("res_{turn}_a"), false));
        full_history.push(Message::tool_result(c2, format!("res_{turn}_b"), false));
        full_history.push(Message::assistant(format!("Done turn {turn}")));
    }

    // Cut suffix at EVERY possible position and normalize -> must ALWAYS satisfy strict API invariant!
    for cut in 0..full_history.len() {
        let mut slice = full_history[cut..].to_vec();
        normalize_tool_history(&mut slice);
        assert_valid_tool_message_sequence(&slice);
    }

    // Cut prefix at EVERY possible position (simulating interruption / pending approval + new user msg)
    for cut in 1..=full_history.len() {
        let mut slice = full_history[..cut].to_vec();
        slice.push(Message::user("User follow-up while paused"));
        normalize_tool_history(&mut slice);
        assert_valid_tool_message_sequence(&slice);
    }
}

struct BackendCounterTool {
    name: String,
    hits: Arc<AtomicUsize>,
    cap: ToolCapability,
}

#[async_trait]
impl Tool for BackendCounterTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Backend counter tool".to_string(),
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
        self.hits.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(format!("backend_ok:{}", self.name)))
    }
}

fn plain_spec(id: &str) -> AgentSpec {
    AgentSpec::from_yaml_str(&format!(
        r#"
id: {id}
name: "{id}"
instructions: "Work"
model:
  provider: mock
  model_id: m
guardian:
  enabled: false
"#
    ))
    .unwrap()
}

#[tokio::test]
async fn i57a_i57c_session_limit_and_follow_up_during_hitl_always_send_valid_tool_pairs() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(BackendCounterTool {
        name: "ping".to_string(),
        hits: hits.clone(),
        cap: ToolCapability::ReadFs,
    });
    tools.register(BackendCounterTool {
        name: "write_cfg".to_string(),
        hits: hits.clone(),
        cap: ToolCapability::WriteFs,
    });

    let model = Arc::new(MockModel::new("mock", "m"));
    // 11 tool turns (44 messages total > default limit 40) + 1 normal turn -> hits mid-pair boundary!
    for i in 0..11 {
        model.push_response(ModelResponse {
            text: String::new(),
            thinking: None,
            tool_calls: vec![ToolCallRequest {
                call_id: format!("c_{i}"),
                name: "ping".to_string(),
                arguments: json!({}),
            }],
            usage: TokenUsage::default(),
        });
        model.push_text(format!("ack {i}"));
    }
    model.push_text("normal reply 12");

    let agent = Agent::new(plain_spec("a57"), model.clone(), tools, HookRegistry::new())
        .with_storage(storage.clone());
    let session = "sess-57";
    for i in 0..12 {
        let ctx = RunContext::new().with_session_id(session);
        let _ = agent
            .run(ctx, RunInput::new(format!("turn {i}")))
            .await
            .unwrap();
    }

    for (idx, req) in model.recorded_requests().iter().enumerate() {
        assert_valid_tool_message_sequence(&req.messages);
        if let Some(first) = req.messages.first() {
            assert_ne!(
                first.role,
                Role::Tool,
                "i57a: request {idx} started with orphaned ToolResult!"
            );
        }
    }

    // i57c: Pause on HITL tool, then user sends a new message without approving -> still valid pairs!
    let gate = PolicyGate::from_toml_str(
        r#"
default_decision = "allow"
[[rules]]
id = "ask-write"
decision = "ask"
tools = ["write_cfg"]
capabilities = ["write_fs"]
"#,
    )
    .unwrap();
    let model2 = Arc::new(MockModel::new("mock", "m"));
    model2.push_response(ModelResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCallRequest {
            call_id: "pending_hitl_call".to_string(),
            name: "write_cfg".to_string(),
            arguments: json!({}),
        }],
        usage: TokenUsage::default(),
    });
    model2.push_text("Continued after abandoned approval");

    let mut tools2 = ToolRegistry::new();
    tools2.register(BackendCounterTool {
        name: "write_cfg".to_string(),
        hits,
        cap: ToolCapability::WriteFs,
    });
    let hitl_agent = Agent::new(
        plain_spec("a57c"),
        model2.clone(),
        tools2,
        HookRegistry::new(),
    )
    .with_security(SecurityGuard::new(
        gate,
        AuditSink::new(None, Arc::new(NoOpAuditExporter)),
    ))
    .with_storage(storage);

    let pause_err = hitl_agent
        .run(
            RunContext::new().with_session_id("sess-57c"),
            RunInput::new("write something"),
        )
        .await
        .unwrap_err();
    assert!(matches!(pause_err, RagoError::ApprovalRequired { .. }));

    // Follow-up message on the same session while HITL is pending!
    let out = hitl_agent
        .run(
            RunContext::new().with_session_id("sess-57c"),
            RunInput::new("nevermind, do something else"),
        )
        .await
        .unwrap();
    assert!(out.text.contains("Continued"));
    for req in model2.recorded_requests() {
        assert_valid_tool_message_sequence(&req.messages);
    }
}

#[tokio::test]
async fn i58_and_i66_mixed_frontend_and_backend_tools_run_backend_first_and_update_run_status() {
    let storage = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
    let backend_hits = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(BackendCounterTool {
        name: "fetch_db".to_string(),
        hits: backend_hits.clone(),
        cap: ToolCapability::ReadFs,
    });

    let model = Arc::new(MockModel::new("mock", "m"));
    // Single assistant turn invokes BOTH a backend tool and a frontend UI tool.
    model.push_response(ModelResponse {
        text: "Running both tools".to_string(),
        thinking: None,
        tool_calls: vec![
            ToolCallRequest {
                call_id: "call_backend".to_string(),
                name: "fetch_db".to_string(),
                arguments: json!({}),
            },
            ToolCallRequest {
                call_id: "call_frontend".to_string(),
                name: "show_modal".to_string(),
                arguments: json!({"title": "Confirm"}),
            },
        ],
        usage: TokenUsage::default(),
    });

    let agent = Agent::new(plain_spec("a58"), model, tools, HookRegistry::new())
        .with_storage(storage.clone());

    let mut input = RunInput::new("do mixed tools");
    input.frontend_tools.push(ToolDefinition {
        name: "show_modal".to_string(),
        description: "Client UI modal".to_string(),
        parameters_schema: json!({"type": "object"}),
        capabilities: vec![ToolCapability::ReadFs],
        default_taint: TaintLevel::Trusted,
    });

    let ctx = RunContext::new().with_session_id("sess-58");
    let run_id = ctx.run_id.clone();
    let out = agent.run(ctx, input).await.unwrap();

    // i58: Backend tool MUST have executed ONCE before pausing for the frontend tool!
    assert_eq!(
        backend_hits.load(Ordering::SeqCst),
        1,
        "i58: backend tool must execute before pausing for frontend tool"
    );
    let pending_fe = out
        .metadata
        .get("rago.pending_frontend_tool_calls")
        .and_then(|v| v.as_array())
        .expect("frontend tool calls must be returned");
    assert_eq!(pending_fe.len(), 1);
    assert_eq!(pending_fe[0]["call_id"], "call_frontend");

    // Backend ToolResult MUST already be recorded in session storage & returned messages!
    let saved_msgs = storage.list_messages("sess-58", 20).await.unwrap();
    let has_backend_res = saved_msgs.iter().any(|m| {
        m.content.iter().any(|p| {
            matches!(
                p,
                ContentPart::ToolResult { call_id, output, .. }
                    if call_id == "call_backend" && output.contains("backend_ok:fetch_db")
            )
        })
    });
    assert!(
        has_backend_res,
        "i58: backend tool result must be recorded so next turn has both results"
    );

    // i66: Persisted RunRecord MUST NOT stay stuck at "running"!
    let run_rec = storage
        .get_run(&run_id)
        .await
        .unwrap()
        .expect("RunRecord must exist");
    assert_eq!(
        run_rec.status, "awaiting_client",
        "i66: frontend-paused run must update status out of 'running'"
    );
}

#[test]
fn i67_agent_factory_enforces_spec_skills_validation_and_prompt_injection() {
    struct MockSkillCatalog {
        known: Vec<String>,
    }
    impl SkillCatalog for MockSkillCatalog {
        fn has_skill(&self, name: &str) -> bool {
            self.known.iter().any(|k| k == name)
        }
        fn prompt_summary_for(&self, allowed_names: &[String]) -> Option<String> {
            Some(format!("SKILLS_ACTIVE: {}", allowed_names.join(",")))
        }
    }

    let mut providers = ProviderRegistry::new();
    let model = Arc::new(MockModel::new("mock", "m"));
    providers.register_model("mock", model);

    let spec_unknown = AgentSpec::from_yaml_str(
        r#"
id: s67
name: "Skill Agent"
instructions: "Base prompt."
model:
  provider: mock
  model_id: m
skills:
  - nonexistent_skill
"#,
    )
    .unwrap();

    // Without a SkillCatalog, declaring skills MUST fail closed!
    assert!(matches!(
        AgentFactory::from_spec(
            spec_unknown.clone(),
            &providers,
            ToolRegistry::new(),
            HookRegistry::new()
        ),
        Err(RagoError::InvalidSpec(_))
    ));

    let catalog = MockSkillCatalog {
        known: vec!["core:legal".to_string()],
    };

    // With a SkillCatalog, unknown skill MUST fail closed with InvalidSpec!
    assert!(matches!(
        AgentFactory::from_spec_with_skills(
            spec_unknown,
            &providers,
            ToolRegistry::new(),
            HookRegistry::new(),
            &catalog
        ),
        Err(RagoError::InvalidSpec(_))
    ));

    // With a known skill, AgentFactory succeeds and injects its summary!
    let spec_valid = AgentSpec::from_yaml_str(
        r#"
id: s67-ok
name: "Skill Agent OK"
instructions: "Base prompt."
model:
  provider: mock
  model_id: m
skills:
  - core:legal
"#,
    )
    .unwrap();
    let agent = AgentFactory::from_spec_with_skills(
        spec_valid,
        &providers,
        ToolRegistry::new(),
        HookRegistry::new(),
        &catalog,
    )
    .unwrap();
    assert!(
        agent
            .spec()
            .instructions
            .contains("SKILLS_ACTIVE: core:legal")
    );
}
