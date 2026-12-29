use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;
use rago_core::{ContentPart, Member, RagoError, RunContext, RunEvent, RunInput};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::protocol::{
    ACP_PROTOCOL_VERSION, AcpContentBlock, AgentCapabilities, AgentInfo, InitializeResult,
    PermissionOutcome, RequestPermissionParams, RequestPermissionResult, SessionCancelParams,
    SessionNewParams, SessionNewResult, SessionPromptParams, SessionPromptResult, SessionUpdate,
    SessionUpdateParams, StopReason,
};

struct AcpSessionState {
    cwd: String,
    active_cancel: Option<CancellationToken>,
}

/// Exposes any `rago_core::Member` (single `Agent` or multi-agent `Team`) as an
/// **Agent Client Protocol (ACP)** JSON-RPC 2.0 server over stdio / duplex streams,
/// allowing IDEs (Zed, JetBrains, VS Code) or Desktop hosts to drive Rago agents natively.
pub struct AcpServer {
    member: Arc<dyn Member>,
    agent_info: AgentInfo,
    sessions: Arc<RwLock<BTreeMap<String, AcpSessionState>>>,
}

impl AcpServer {
    pub fn new(member: Arc<dyn Member>) -> Self {
        let info = AgentInfo {
            name: member.name().to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        Self {
            member,
            agent_info: info,
            sessions: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn with_agent_info(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.agent_info = AgentInfo {
            name: name.into(),
            version: version.into(),
        };
        self
    }

    /// Runs the newline-delimited ACP JSON-RPC 2.0 server loop over `reader` and `writer`.
    pub async fn serve_io<R, W>(&self, mut reader: R, mut writer: W) -> Result<(), RagoError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        let mut next_cb_id = 1000u64;

        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| RagoError::Internal(format!("acp server read error: {e}")))?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": { "code": -32700, "message": format!("parse error: {e}") }
                        }),
                    )
                    .await?;
                    continue;
                }
            };

            let id = msg.get("id").cloned();
            let method = msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

            match method {
                "initialize" => {
                    let res = InitializeResult {
                        protocol_version: ACP_PROTOCOL_VERSION,
                        agent_info: self.agent_info.clone(),
                        agent_capabilities: AgentCapabilities {
                            load_session: false,
                            streaming: true,
                            permissions: true,
                        },
                    };
                    if let Some(req_id) = id {
                        write_json_line(
                            &mut writer,
                            &json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
                        )
                        .await?;
                    }
                }
                "session/new" => {
                    let parsed: Result<SessionNewParams, _> = serde_json::from_value(params);
                    match parsed {
                        Ok(p) => {
                            let sid = format!("acp_{}", Uuid::new_v4());
                            self.sessions.write().await.insert(
                                sid.clone(),
                                AcpSessionState {
                                    cwd: p.cwd,
                                    active_cancel: None,
                                },
                            );
                            if let Some(req_id) = id {
                                write_json_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": SessionNewResult { session_id: sid }
                                    }),
                                )
                                .await?;
                            }
                        }
                        Err(e) => {
                            if let Some(req_id) = id {
                                write_json_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "error": { "code": -32602, "message": e.to_string() }
                                    }),
                                )
                                .await?;
                            }
                        }
                    }
                }
                "session/cancel" => {
                    if let Ok(p) = serde_json::from_value::<SessionCancelParams>(params)
                        && let Some(sess) = self.sessions.read().await.get(&p.session_id)
                        && let Some(ref cancel) = sess.active_cancel
                    {
                        cancel.cancel();
                    }
                    if let Some(req_id) = id {
                        write_json_line(
                            &mut writer,
                            &json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                        )
                        .await?;
                    }
                }
                "session/prompt" => {
                    let parsed: Result<SessionPromptParams, _> = serde_json::from_value(params);
                    let req_id = id.unwrap_or(Value::Null);
                    let Ok(p) = parsed else {
                        write_json_line(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32602, "message": "invalid session/prompt params" }
                            }),
                        )
                        .await?;
                        continue;
                    };

                    let cwd = self
                        .sessions
                        .read()
                        .await
                        .get(&p.session_id)
                        .map(|s| s.cwd.clone());
                    let Some(cwd) = cwd else {
                        write_json_line(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32001, "message": format!("unknown ACP session '{}'", p.session_id) }
                            }),
                        )
                        .await?;
                        continue;
                    };

                    let cancel = CancellationToken::new();
                    if let Some(sess) = self.sessions.write().await.get_mut(&p.session_id) {
                        sess.active_cancel = Some(cancel.clone());
                    }

                    let mut ctx = RunContext::new()
                        .with_session_id(&p.session_id)
                        .with_cancel(cancel);
                    ctx.metadata.insert("rago.acp.cwd".to_string(), json!(cwd));
                    let run_input = acp_blocks_to_run_input(&p.prompt);

                    let stream = match self.member.run_stream(ctx, run_input).await {
                        Ok(s) => s,
                        Err(err) => {
                            write_json_line(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": { "code": -32000, "message": err.to_string() }
                                }),
                            )
                            .await?;
                            continue;
                        }
                    };

                    let stop_reason = self
                        .pump_prompt_stream(
                            &p.session_id,
                            stream,
                            &mut reader,
                            &mut writer,
                            &mut next_cb_id,
                        )
                        .await?;

                    write_json_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": SessionPromptResult { stop_reason }
                        }),
                    )
                    .await?;
                }
                _ => {
                    if let Some(req_id) = id {
                        write_json_line(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32601, "message": format!("method '{method}' not found") }
                            }),
                        )
                        .await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn pump_prompt_stream<R, W>(
        &self,
        session_id: &str,
        mut stream: futures::stream::BoxStream<'static, Result<RunEvent, RagoError>>,
        reader: &mut R,
        writer: &mut W,
        next_cb_id: &mut u64,
    ) -> Result<StopReason, RagoError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut stop_reason = StopReason::EndTurn;
        let mut streamed_text = false;

        while let Some(item) = stream.next().await {
            match item {
                Ok(RunEvent::ThinkingDelta { text }) => {
                    send_update(
                        writer,
                        session_id,
                        SessionUpdate::AgentThoughtChunk { text },
                    )
                    .await?;
                }
                Ok(RunEvent::TextDelta { text }) => {
                    streamed_text = true;
                    send_update(
                        writer,
                        session_id,
                        SessionUpdate::AgentMessageChunk { text },
                    )
                    .await?;
                }
                Ok(RunEvent::ToolCallRequested {
                    call_id,
                    tool_name,
                    args_redacted,
                }) => {
                    send_update(
                        writer,
                        session_id,
                        SessionUpdate::ToolCall {
                            tool_call_id: call_id,
                            title: tool_name,
                            arguments: args_redacted,
                        },
                    )
                    .await?;
                }
                Ok(RunEvent::ToolCallCompleted {
                    call_id,
                    tool_name,
                    is_error,
                    output,
                    ..
                }) => {
                    send_update(
                        writer,
                        session_id,
                        SessionUpdate::ToolCallUpdate {
                            tool_call_id: call_id,
                            status: if is_error { "failed" } else { "completed" }.to_string(),
                            output: output.or(Some(tool_name)),
                        },
                    )
                    .await?;
                }
                Ok(RunEvent::ApprovalRequired {
                    checkpoint_id,
                    tool_name,
                    summary,
                    ..
                }) => {
                    // Issue cooperative ACP `session/request_permission` callback to client!
                    let cb_id = *next_cb_id;
                    *next_cb_id += 1;
                    let perm_req = RequestPermissionParams {
                        session_id: session_id.to_string(),
                        tool_call_id: checkpoint_id,
                        tool_name,
                        summary,
                        arguments: json!({}),
                    };
                    write_json_line(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": cb_id,
                            "method": "session/request_permission",
                            "params": perm_req
                        }),
                    )
                    .await?;

                    // Read client's permission response from duplex stream.
                    let mut resp_line = String::new();
                    if reader.read_line(&mut resp_line).await.unwrap_or(0) > 0
                        && let Ok(val) = serde_json::from_str::<Value>(resp_line.trim())
                        && let Some(res) = val.get("result")
                        && let Ok(parsed) =
                            serde_json::from_value::<RequestPermissionResult>(res.clone())
                        && matches!(
                            parsed.outcome,
                            PermissionOutcome::RejectOnce
                                | PermissionOutcome::RejectAlways
                                | PermissionOutcome::Cancelled
                        )
                    {
                        stop_reason = StopReason::Refusal;
                    }
                }
                Ok(RunEvent::RunCompleted { output }) => {
                    if !streamed_text && !output.text.is_empty() {
                        send_update(
                            writer,
                            session_id,
                            SessionUpdate::AgentMessageChunk { text: output.text },
                        )
                        .await?;
                    }
                    stop_reason = StopReason::EndTurn;
                }
                Ok(RunEvent::RunPaused { .. }) => {
                    if stop_reason == StopReason::EndTurn {
                        stop_reason = StopReason::Refusal;
                    }
                }
                Ok(RunEvent::RunFailed { error_code, .. }) => {
                    if error_code == "cancelled" || error_code == "CANCELLED" {
                        stop_reason = StopReason::Cancelled;
                    } else {
                        stop_reason = StopReason::Refusal;
                    }
                }
                Ok(_) => {}
                Err(RagoError::Cancelled) => {
                    stop_reason = StopReason::Cancelled;
                }
                Err(_) => {
                    stop_reason = StopReason::Refusal;
                }
            }
        }
        Ok(stop_reason)
    }
}

fn acp_blocks_to_run_input(blocks: &[AcpContentBlock]) -> RunInput {
    let mut text_parts = Vec::new();
    let mut attachments = Vec::new();
    for blk in blocks {
        match blk {
            AcpContentBlock::Text { text } => text_parts.push(text.clone()),
            AcpContentBlock::Image { data, mime_type } => {
                attachments.push(ContentPart::Image {
                    url: None,
                    base64: Some(data.clone()),
                    mime_type: mime_type.clone(),
                });
            }
            AcpContentBlock::Resource { uri, text } => {
                if let Some(t) = text {
                    text_parts.push(format!("[Resource: {uri}]\n{t}"));
                } else {
                    text_parts.push(format!("[Resource: {uri}]"));
                }
            }
        }
    }
    let mut input = RunInput::new(text_parts.join("\n"));
    for att in attachments {
        input = input.with_attachment(att);
    }
    input
}

async fn send_update<W: AsyncWrite + Unpin>(
    writer: &mut W,
    session_id: &str,
    update: SessionUpdate,
) -> Result<(), RagoError> {
    write_json_line(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": SessionUpdateParams {
                session_id: session_id.to_string(),
                update
            }
        }),
    )
    .await
}

async fn write_json_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &Value,
) -> Result<(), RagoError> {
    let mut raw = serde_json::to_string(payload)?;
    raw.push('\n');
    writer
        .write_all(raw.as_bytes())
        .await
        .map_err(|e| RagoError::Internal(format!("acp write error: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| RagoError::Internal(format!("acp flush error: {e}")))?;
    Ok(())
}
