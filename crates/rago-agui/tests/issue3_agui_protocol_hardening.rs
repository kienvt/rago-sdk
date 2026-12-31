#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use rago_agui::{
    AgUiAdapter, AgUiEvent, AgUiEventTranslator, AgUiResume, AgUiResumeStatus, AgUiRunOutcome,
    RunAgentInput, agui_input_to_rago_input,
};
use rago_core::{
    ContentPart, Member, RagoError, RunContext, RunEvent, RunInput, RunOutput, TokenUsage,
    ToolCapability,
};
use serde_json::json;

#[test]
fn i91b_translator_never_duplicates_already_streamed_text_on_run_completed() {
    let mut tr = AgUiEventTranslator::new("t1", "r1");
    let mut events = Vec::new();
    events.extend(tr.translate(RunEvent::TextDelta {
        text: "Thinking result.".to_string(),
    }));
    // Tool call closes active_message_id -> None
    events.extend(tr.translate(RunEvent::ToolCallRequested {
        call_id: "tc1".to_string(),
        tool_name: "lookup".to_string(),
        args_redacted: json!({}),
    }));
    events.extend(tr.translate(RunEvent::RunCompleted {
        output: RunOutput {
            run_id: "r1".to_string(),
            text: "Thinking result.".to_string(),
            usage: TokenUsage::default(),
            turns: 1,
            messages: vec![],
            metadata: Default::default(),
        },
    }));

    let text_chunks: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgUiEvent::TextMessageContent { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text_chunks,
        vec!["Thinking result.".to_string()],
        "i91b: RunCompleted must NOT duplicate text that was already streamed!"
    );
}

#[test]
fn i92_and_i93_subagent_lifecycle_suppressed_and_concurrent_message_ids_isolated() {
    let mut tr = AgUiEventTranslator::new("t1", "r1");
    let mut events = Vec::new();

    // Interleaved concurrent deltas from two parallel Broadcast/Tasks workers!
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_a".to_string(),
        event: Box::new(RunEvent::TextDelta {
            text: "Hello ".to_string(),
        }),
    }));
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_b".to_string(),
        event: Box::new(RunEvent::TextDelta {
            text: "World ".to_string(),
        }),
    }));
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_a".to_string(),
        event: Box::new(RunEvent::TextDelta {
            text: "from A".to_string(),
        }),
    }));
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_b".to_string(),
        event: Box::new(RunEvent::TextDelta {
            text: "from B".to_string(),
        }),
    }));

    // Child A pauses for HITL -> child ApprovalRequired & RunPaused MUST be suppressed on root!
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_a".to_string(),
        event: Box::new(RunEvent::ApprovalRequired {
            checkpoint_id: "child_cp_internal".to_string(),
            tool_name: "deploy".to_string(),
            capability: ToolCapability::ExternalWrite,
            summary: "child approval".to_string(),
            diff_preview: None,
        }),
    }));
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_a".to_string(),
        event: Box::new(RunEvent::RunPaused {
            checkpoint_id: "child_cp_internal".to_string(),
        }),
    }));

    // Child B fails under ContinuePartial -> MUST NOT emit root RUN_ERROR!
    events.extend(tr.translate(RunEvent::SubAgentEvent {
        parent_run_id: "r1".to_string(),
        child_agent_id: "worker_b".to_string(),
        event: Box::new(RunEvent::RunFailed {
            error_code: "TIMEOUT".to_string(),
            safe_message: "child timed out".to_string(),
        }),
    }));

    // Verify i92: ZERO RunFinished, ZERO RunError, and ZERO child ApprovalRequired emitted so far!
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgUiEvent::RunFinished { .. } | AgUiEvent::RunError { .. }
        )),
        "i92: child lifecycle events must NEVER terminate the root AG-UI stream!"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgUiEvent::Custom { name, .. } if name == "rago.hitl_approval"
        )),
        "i92: child ApprovalRequired must be suppressed until root Team emits parent checkpoint!"
    );

    // Verify i93: worker_a and worker_b received DISTINCT messageIds, and each message concatenated cleanly!
    let mut by_mid: HashMap<String, String> = HashMap::new();
    for e in &events {
        if let AgUiEvent::TextMessageContent {
            message_id, delta, ..
        } = e
        {
            by_mid
                .entry(message_id.clone())
                .or_default()
                .push_str(delta);
        }
    }
    assert_eq!(
        by_mid.len(),
        2,
        "i93: concurrent children must have distinct messageIds; got: {by_mid:?}"
    );
    let values: Vec<String> = by_mid.into_values().collect();
    assert!(values.contains(&"Hello from A".to_string()));
    assert!(values.contains(&"World from B".to_string()));

    // Now root Team emits its own resumable ApprovalRequired + RunPaused -> emits interrupt!
    let root_evts = {
        let mut v = tr.translate(RunEvent::ApprovalRequired {
            checkpoint_id: "team_cp_root".to_string(),
            tool_name: "deploy".to_string(),
            capability: ToolCapability::ExternalWrite,
            summary: "team approval".to_string(),
            diff_preview: None,
        });
        v.extend(tr.translate(RunEvent::RunPaused {
            checkpoint_id: "team_cp_root".to_string(),
        }));
        v
    };
    assert!(root_evts.iter().any(|e| matches!(
        e,
        AgUiEvent::RunFinished {
            outcome: Some(AgUiRunOutcome::Interrupt { interrupts }),
            ..
        } if interrupts.len() == 1 && interrupts[0].id == "team_cp_root"
    )));
}

#[test]
fn i97_and_i98_agui_accepts_reasoning_activity_roles_and_structured_media_parts() {
    let raw = json!({
        "threadId": "th-1",
        "runId": "run-1",
        "messages": [
            { "id": "m0", "role": "reasoning", "content": "Internal CoT" },
            { "id": "m1", "role": "activity", "content": "Searching..." },
            {
                "id": "m2",
                "role": "user",
                "content": [
                    { "type": "text", "text": "Analyze this media" },
                    {
                        "type": "image",
                        "source": { "type": "data", "value": "aGVsbG8=", "mimeType": "image/png" },
                        "detail": "high"
                    },
                    {
                        "type": "document",
                        "source": { "type": "url", "value": "https://example.com/law.pdf", "mimeType": "application/pdf" },
                        "filename": "law.pdf"
                    },
                    {
                        "type": "audio",
                        "source": { "type": "data", "value": "YXVkaW8=", "mimeType": "audio/wav" }
                    }
                ]
            }
        ]
    });

    let input: RunAgentInput = serde_json::from_value(raw).unwrap();
    let rago_in = agui_input_to_rago_input(&input);

    // i97: reasoning & activity messages were filtered out from LLM history!
    assert!(rago_in.history.is_empty());
    assert_eq!(rago_in.message, "Analyze this media");

    // i98: image + document + audio converted cleanly into ContentPart attachments!
    assert_eq!(rago_in.attachments.len(), 3);
    assert!(matches!(
        &rago_in.attachments[0],
        ContentPart::Image {
            base64: Some(b),
            mime_type,
            ..
        } if b == "aGVsbG8=" && mime_type == "image/png"
    ));
    assert!(matches!(
        &rago_in.attachments[1],
        ContentPart::File {
            filename,
            url: Some(u),
            mime_type,
            ..
        } if filename == "law.pdf" && u == "https://example.com/law.pdf" && mime_type == "application/pdf"
    ));
    assert!(matches!(
        &rago_in.attachments[2],
        ContentPart::File {
            mime_type,
            base64: Some(b),
            ..
        } if mime_type == "audio/wav" && b == "YXVkaW8="
    ));
}

struct PausingMockMember;

#[async_trait]
impl Member for PausingMockMember {
    fn id(&self) -> &str {
        "agui-hitl-94"
    }

    fn name(&self) -> &str {
        "AG-UI HITL 94"
    }

    fn capabilities(&self) -> &[ToolCapability] {
        &[]
    }

    async fn run(&self, _ctx: RunContext, _input: RunInput) -> Result<RunOutput, RagoError> {
        Err(RagoError::ApprovalRequired {
            checkpoint_id: "cp_agui_94".to_string(),
        })
    }

    async fn run_stream(
        &self,
        _ctx: RunContext,
        _input: RunInput,
    ) -> Result<futures::stream::BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let events = vec![
            Ok(RunEvent::ApprovalRequired {
                checkpoint_id: "cp_agui_94".to_string(),
                tool_name: "publish_doc".to_string(),
                capability: ToolCapability::ExternalWrite,
                summary: "Confirm publish".to_string(),
                diff_preview: None,
            }),
            Ok(RunEvent::RunPaused {
                checkpoint_id: "cp_agui_94".to_string(),
            }),
        ];
        Ok(futures::stream::iter(events).boxed())
    }

    async fn resume_approval_stream(
        &self,
        ctx: RunContext,
        checkpoint_id: &str,
        decision: &str,
        _feedback: Option<String>,
    ) -> Result<futures::stream::BoxStream<'static, Result<RunEvent, RagoError>>, RagoError> {
        let msg = format!("Document published cleanly! ({checkpoint_id}:{decision})");
        let events = vec![
            Ok(RunEvent::TextDelta { text: msg.clone() }),
            Ok(RunEvent::RunCompleted {
                output: RunOutput {
                    run_id: ctx.run_id,
                    text: msg,
                    usage: TokenUsage::default(),
                    turns: 1,
                    messages: vec![],
                    metadata: Default::default(),
                },
            }),
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

#[tokio::test]
async fn i94_agui_adapter_supports_native_hitl_interrupt_and_resume_protocol() {
    let adapter = AgUiAdapter::for_member(Arc::new(PausingMockMember));

    // 1. Initial run pauses with AG-UI 1.0 `RUN_FINISHED { outcome: { type: "interrupt", interrupts: [{ id }] } }`
    let req1 = RunAgentInput {
        thread_id: "th-94".to_string(),
        run_id: "run-94".to_string(),
        messages: vec![rago_agui::AgUiMessage::user("u1", "Publish now")],
        ..Default::default()
    };
    let evts1: Vec<AgUiEvent> = adapter
        .run_stream(RunContext::new(), req1)
        .await
        .unwrap()
        .collect()
        .await;

    let interrupt_id = evts1
        .iter()
        .find_map(|e| match e {
            AgUiEvent::RunFinished {
                outcome: Some(AgUiRunOutcome::Interrupt { interrupts }),
                ..
            } => interrupts.first().map(|i| i.id.clone()),
            _ => None,
        })
        .expect(
            "i94: paused AG-UI run must emit RUN_FINISHED with outcome='interrupt' and interrupt.id",
        );

    // 2. Resume natively via `RunAgentInput.resume`!
    let req2 = RunAgentInput {
        thread_id: "th-94".to_string(),
        run_id: "run-94".to_string(),
        resume: Some(vec![AgUiResume {
            interrupt_id: Some(interrupt_id),
            status: Some(AgUiResumeStatus::Resolved),
            payload: json!({ "decision": "approve_once" }),
        }]),
        ..Default::default()
    };
    let evts2: Vec<AgUiEvent> = adapter
        .run_stream(RunContext::new(), req2)
        .await
        .unwrap()
        .collect()
        .await;

    let joined: String = evts2
        .iter()
        .filter_map(|e| match e {
            AgUiEvent::TextMessageContent { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        joined.contains("Document published cleanly! (cp_agui_94:approve_once)"),
        "i94: resumed AG-UI run must stream final text; got: {joined}"
    );
    assert!(evts2.iter().any(|e| matches!(
        e,
        AgUiEvent::RunFinished {
            outcome: Some(AgUiRunOutcome::Success),
            ..
        }
    )));
}
