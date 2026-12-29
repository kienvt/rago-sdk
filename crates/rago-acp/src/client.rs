use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use rago_core::{RagoError, RunEvent};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    ACP_PROTOCOL_VERSION, AcpContentBlock, ClientCapabilities, InitializeParams, InitializeResult,
    McpServerSpec, PermissionOutcome, RequestPermissionParams, RequestPermissionResult,
    SessionCancelParams, SessionNewParams, SessionNewResult, SessionPromptParams,
    SessionPromptResult, SessionUpdate, SessionUpdateParams,
};

/// Pluggable cooperative permission handler for inbound `session/request_permission` callbacks
/// sent by external ACP agents (`agy acp`, `claude-agent-acp`, `pi-acp`).
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    async fn decide(&self, req: &RequestPermissionParams) -> PermissionOutcome;
}

/// Default fail-closed permission handler rejecting sensitive tool requests unless explicitly wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllPermissionHandler;

#[async_trait]
impl PermissionHandler for DenyAllPermissionHandler {
    async fn decide(&self, _req: &RequestPermissionParams) -> PermissionOutcome {
        PermissionOutcome::RejectOnce
    }
}

/// Closure adapter for wiring PolicyGate or HITL UI modals into `AcpClient`.
pub struct FnPermissionHandler<F>(pub F)
where
    F: Fn(&RequestPermissionParams) -> PermissionOutcome + Send + Sync;

#[async_trait]
impl<F> PermissionHandler for FnPermissionHandler<F>
where
    F: Fn(&RequestPermissionParams) -> PermissionOutcome + Send + Sync,
{
    async fn decide(&self, req: &RequestPermissionParams) -> PermissionOutcome {
        (self.0)(req)
    }
}

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RagoError>>>>>;

/// **Agent Client Protocol (ACP) Client** supervising external CLI coding agents
/// (`agy acp`, `claude-agent-acp`, `pi-acp`, or any ACP stdio binary) and translating
/// their `session/update` streams directly into `rago_core::RunEvent`s.
pub struct AcpClient {
    out_tx: mpsc::Sender<String>,
    pending: PendingRpcMap,
    update_subscribers: Arc<Mutex<HashMap<String, mpsc::Sender<RunEvent>>>>,
    next_id: AtomicU64,
    shutdown: CancellationToken,
    _child: Option<Mutex<Child>>,
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl AcpClient {
    /// Spawns an external ACP agent binary over stdio with **strict environment scrubbing**
    /// (`env_clear()` + explicit allowlist) so parent secrets/API keys are never leaked unintentionally.
    pub fn spawn_process(
        program: &str,
        args: &[&str],
        env_allowlist: &[&str],
        permission_handler: Arc<dyn PermissionHandler>,
    ) -> Result<Self, RagoError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();

        // Always keep minimal safe POSIX vars + explicit allowlist.
        for key in ["PATH", "HOME", "LANG", "LC_ALL", "TERM"]
            .into_iter()
            .chain(env_allowlist.iter().copied())
        {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            RagoError::Internal(format!("failed spawning ACP agent '{program}': {e}"))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RagoError::Internal("ACP child stdin unavailable".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RagoError::Internal("ACP child stdout unavailable".to_string()))?;

        let mut client = Self::from_io(BufReader::new(stdout), stdin, permission_handler);
        client._child = Some(Mutex::new(child));
        Ok(client)
    }

    /// Connects an `AcpClient` over any async `reader`/`writer` pair (ideal for duplex testing or custom transports).
    pub fn from_io<R, W>(
        reader: R,
        mut writer: W,
        permission_handler: Arc<dyn PermissionHandler>,
    ) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let update_subscribers: Arc<Mutex<HashMap<String, mpsc::Sender<RunEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let shutdown = CancellationToken::new();

        // Writer pump task
        let writer_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                let maybe_line = tokio::select! {
                    _ = writer_shutdown.cancelled() => break,
                    item = out_rx.recv() => item,
                };
                let Some(mut line) = maybe_line else {
                    break;
                };
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        });

        // Reader dispatch task (handles responses, `session/update` notifications, and `session/request_permission` callbacks)
        let pending_bg = Arc::clone(&pending);
        let subs_bg = Arc::clone(&update_subscribers);
        let out_tx_bg = out_tx.clone();
        let reader_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut reader = reader;
            let mut line = String::new();
            loop {
                line.clear();
                let read_res = tokio::select! {
                    _ = reader_shutdown.cancelled() => break,
                    res = reader.read_line(&mut line) => res,
                };
                let Ok(n) = read_res else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                if let Some(method) = val.get("method").and_then(Value::as_str) {
                    match method {
                        "session/update" => {
                            if let Some(params) = val.get("params").cloned()
                                && let Ok(upd) =
                                    serde_json::from_value::<SessionUpdateParams>(params)
                                && let Some(evt) = map_acp_update_to_run_event(upd.update)
                            {
                                let tx_opt = {
                                    let guard = subs_bg.lock().await;
                                    guard.get(&upd.session_id).cloned()
                                };
                                if let Some(tx) = tx_opt {
                                    let _ = tx.send(evt).await;
                                }
                            }
                        }
                        "session/request_permission" => {
                            let req_id = val.get("id").cloned().unwrap_or(Value::Null);
                            let outcome = if let Some(params) = val.get("params").cloned()
                                && let Ok(req) =
                                    serde_json::from_value::<RequestPermissionParams>(params)
                            {
                                permission_handler.decide(&req).await
                            } else {
                                PermissionOutcome::RejectOnce
                            };
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": RequestPermissionResult { outcome }
                            });
                            if let Ok(raw) = serde_json::to_string(&resp) {
                                let _ = out_tx_bg.send(raw).await;
                            }
                        }
                        _ => {}
                    }
                } else if let Some(id_num) = val.get("id").and_then(Value::as_u64) {
                    let tx_opt = pending_bg.lock().await.remove(&id_num);
                    if let Some(tx) = tx_opt {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("ACP peer returned error");
                            let _ = tx.send(Err(RagoError::Internal(msg.to_string())));
                        } else {
                            let result = val.get("result").cloned().unwrap_or(Value::Null);
                            let _ = tx.send(Ok(result));
                        }
                    }
                }
            }
        });

        Self {
            out_tx,
            pending,
            update_subscribers,
            next_id: AtomicU64::new(1),
            shutdown,
            _child: None,
        }
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, RagoError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        self.out_tx
            .send(payload)
            .await
            .map_err(|_| RagoError::Internal("ACP transport closed".to_string()))?;

        rx.await.map_err(|_| {
            RagoError::Internal("ACP peer disconnected before responding".to_string())
        })?
    }

    pub async fn initialize(
        &self,
        client_capabilities: ClientCapabilities,
    ) -> Result<InitializeResult, RagoError> {
        let raw = self
            .rpc_call(
                "initialize",
                serde_json::to_value(InitializeParams {
                    protocol_version: ACP_PROTOCOL_VERSION,
                    client_capabilities,
                })?,
            )
            .await?;
        serde_json::from_value(raw).map_err(RagoError::from)
    }

    pub async fn session_new(
        &self,
        cwd: impl Into<String>,
        mcp_servers: Vec<McpServerSpec>,
    ) -> Result<SessionNewResult, RagoError> {
        let raw = self
            .rpc_call(
                "session/new",
                serde_json::to_value(SessionNewParams {
                    cwd: cwd.into(),
                    mcp_servers,
                })?,
            )
            .await?;
        serde_json::from_value(raw).map_err(RagoError::from)
    }

    /// Sends a `session/prompt` turn and returns both a real-time `RunEvent` stream of
    /// `session/update` notifications and the final `SessionPromptResult`.
    pub async fn prompt_collect(
        &self,
        session_id: &str,
        prompt: Vec<AcpContentBlock>,
    ) -> Result<(SessionPromptResult, Vec<RunEvent>), RagoError> {
        let (tx, mut rx) = mpsc::channel::<RunEvent>(128);
        self.update_subscribers
            .lock()
            .await
            .insert(session_id.to_string(), tx);

        let raw = self
            .rpc_call(
                "session/prompt",
                serde_json::to_value(SessionPromptParams {
                    session_id: session_id.to_string(),
                    prompt,
                })?,
            )
            .await;

        self.update_subscribers.lock().await.remove(session_id);

        let mut events = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            events.push(evt);
        }

        let res: SessionPromptResult = serde_json::from_value(raw?)?;
        Ok((res, events))
    }

    /// Opens a live `RunEvent` stream for a session (can be piped directly into `rago-agui`!).
    pub async fn subscribe_session(&self, session_id: &str) -> BoxStream<'static, RunEvent> {
        let (tx, rx) = mpsc::channel::<RunEvent>(128);
        self.update_subscribers
            .lock()
            .await
            .insert(session_id.to_string(), tx);
        futures::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|e| (e, rx)) }).boxed()
    }

    pub async fn cancel_session(&self, session_id: &str) -> Result<(), RagoError> {
        let _ = self
            .rpc_call(
                "session/cancel",
                serde_json::to_value(SessionCancelParams {
                    session_id: session_id.to_string(),
                })?,
            )
            .await?;
        Ok(())
    }
}

fn map_acp_update_to_run_event(update: SessionUpdate) -> Option<RunEvent> {
    match update {
        SessionUpdate::AgentThoughtChunk { text } => Some(RunEvent::ThinkingDelta { text }),
        SessionUpdate::AgentMessageChunk { text } => Some(RunEvent::TextDelta { text }),
        SessionUpdate::ToolCall {
            tool_call_id,
            title,
            arguments,
        } => Some(RunEvent::ToolCallRequested {
            call_id: tool_call_id,
            tool_name: title,
            args_redacted: arguments,
        }),
        SessionUpdate::ToolCallUpdate {
            tool_call_id,
            status,
            output,
        } => Some(RunEvent::ToolCallCompleted {
            call_id: tool_call_id,
            tool_name: String::new(),
            is_error: status.eq_ignore_ascii_case("failed"),
            duration_ms: 0,
            output,
        }),
        SessionUpdate::Plan { .. } => None,
    }
}
