#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Regression tests for the AG-UI wire-format findings of issue #4.

use rago_agui::{
    AgUiEvent, AgUiInterrupt, AgUiResumeStatus, AgUiRunOutcome, RunAgentInput,
    agui_input_to_rago_input,
};
use serde_json::{Value, json};

fn input(extra: Value) -> RunAgentInput {
    let mut body = json!({
        "threadId": "t", "runId": "r", "messages": [{ "id": "1", "role": "user", "content": "x" }]
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    serde_json::from_value(body).unwrap()
}

#[test]
fn i116_resume_accepts_the_standard_array_and_the_older_single_object() {
    let entry = json!({ "interruptId": "cp", "status": "resolved", "payload": true });
    for resume in [json!([entry]), entry] {
        let parsed = input(json!({ "resume": resume })).resume.unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].interrupt_id.as_deref(), Some("cp"));
        assert_eq!(parsed[0].status, Some(AgUiResumeStatus::Resolved));
    }
    assert!(input(json!({ "resume": null })).resume.is_none());
}

#[test]
fn i117_outcome_is_a_tagged_object() {
    let finished = |outcome| {
        serde_json::to_value(AgUiEvent::RunFinished {
            thread_id: "t".into(),
            run_id: "r".into(),
            result: None,
            outcome: Some(outcome),
            timestamp: None,
        })
        .unwrap()
    };
    assert_eq!(
        finished(AgUiRunOutcome::Success)["outcome"],
        json!({ "type": "success" })
    );
    let interrupt: AgUiInterrupt =
        serde_json::from_value(json!({ "id": "cp", "reason": "approval_required" })).unwrap();
    let event = finished(AgUiRunOutcome::Interrupt {
        interrupts: vec![interrupt],
    });
    assert_eq!(event["outcome"]["type"], "interrupt");
    assert_eq!(event["outcome"]["interrupts"][0]["id"], "cp");
}

#[test]
fn i97_activity_messages_with_object_content_are_accepted_and_not_sent_to_the_model() {
    let parsed = input(json!({ "messages": [
        { "id": "1", "role": "activity", "activityType": "PLAN", "content": { "steps": [1] } },
        { "id": "2", "role": "user", "content": "chào" }
    ] }));
    let run = agui_input_to_rago_input(&parsed);
    assert_eq!(run.message, "chào");
    assert!(run.history.is_empty());
    assert!(run.client_history, "AG-UI transcripts come from the client");
}

#[test]
fn i136_reasoning_can_be_left_out_of_the_stream() {
    use rago_agui::{AgUiEventTranslator, ReasoningEventMode};
    use rago_core::RunEvent;

    let mut hidden =
        AgUiEventTranslator::new("t", "r").with_reasoning_mode(ReasoningEventMode::Hidden);
    let mut events = hidden.translate(RunEvent::ThinkingDelta {
        text: "bí mật".into(),
    });
    events.extend(hidden.translate(RunEvent::TextDelta {
        text: "chào".into(),
    }));
    let wire = serde_json::to_string(&events).unwrap();
    assert!(wire.contains("RUN_STARTED") && wire.contains("chào"));
    assert!(!wire.contains("bí mật") && !wire.contains("REASONING") && !wire.contains("THINKING"));
}
