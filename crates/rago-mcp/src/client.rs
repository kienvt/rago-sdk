use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use rmcp::model::{CallToolRequestParams, RequestMetaObject, Tool as McpToolInfo};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::RwLock;

use crate::config::{McpServerConfig, McpTransportConfig, http_headers};

/// Managed connection to a single external MCP server via official `rmcp`.
/// Supports concurrent tool invocations via `RwLock` read guards, per-call timeouts,
/// per-call `_meta` tenant/subject/session propagation, and supervised `stdio` restarts.
pub struct McpClient {
    config: McpServerConfig,
    service: RwLock<Option<RunningService<RoleClient, ()>>>,
    restart_count: AtomicU32,
}

impl McpClient {
    /// Connects to the MCP server configured in `config` and completes the MCP `initialize` handshake.
    pub async fn connect(config: McpServerConfig) -> Result<Arc<Self>, RagoError> {
        config.validate()?;
        let running = spawn_rmcp_service(&config).await?;
        Ok(Arc::new(Self {
            config,
            service: RwLock::new(Some(running)),
            restart_count: AtomicU32::new(0),
        }))
    }

    pub fn server_id(&self) -> &str {
        &self.config.server_id
    }

    pub fn restart_count(&self) -> u32 {
        self.restart_count.load(Ordering::SeqCst)
    }

    /// Queries all tools exposed by the connected MCP server and wraps each as a `rago_core::Tool`
    /// with `<server_id>__<tool_name>` namespace and mandatory `TaintLevel::Untrusted`.
    pub async fn discover_tools(self: &Arc<Self>) -> Result<Vec<Arc<dyn Tool>>, RagoError> {
        let raw_tools = self.list_raw_tools().await?;
        let mut adapters: Vec<Arc<dyn Tool>> = Vec::with_capacity(raw_tools.len());
        for info in raw_tools {
            adapters.push(Arc::new(McpToolAdapter::new(Arc::clone(self), info)));
        }
        Ok(adapters)
    }

    async fn list_raw_tools(&self) -> Result<Vec<McpToolInfo>, RagoError> {
        let guard = self.service.read().await;
        let svc = guard.as_ref().ok_or_else(|| RagoError::ToolExecution {
            tool: self.config.server_id.clone(),
            reason: "MCP client is not connected".to_string(),
        })?;
        let list_timeout = handshake_timeout_for(&self.config);
        tokio::time::timeout(list_timeout, svc.list_all_tools())
            .await
            .map_err(|_| RagoError::ToolTimeout {
                tool: format!("{}__tools_list", self.config.server_id),
                timeout_secs: list_timeout.as_secs(),
            })?
            .map_err(|e| RagoError::ToolExecution {
                tool: self.config.server_id.clone(),
                reason: format!("MCP tools/list failed: {e}"),
            })
    }

    /// Invokes a remote/stdio MCP tool by its raw tool name without per-call context.
    pub async fn call_raw_tool(
        &self,
        raw_tool_name: &str,
        args: Value,
    ) -> Result<ToolOutput, RagoError> {
        self.call_raw_tool_with_context(None, raw_tool_name, args)
            .await
    }

    /// Invokes a remote/stdio MCP tool concurrently (read lock), applying `tool_timeout_secs`,
    /// propagating `(tenant_id, subject_id, session_id, run_id)` via MCP `_meta`, and
    /// performing supervised restart if a `stdio` child process crashes.
    pub async fn call_raw_tool_with_context(
        &self,
        ctx: Option<&RunContext>,
        raw_tool_name: &str,
        args: Value,
    ) -> Result<ToolOutput, RagoError> {
        let args_map: Option<Map<String, Value>> = match args {
            Value::Object(map) => Some(map),
            Value::Null => None,
            other => {
                let mut m = Map::new();
                m.insert("value".to_string(), other);
                Some(m)
            }
        };

        let meta_opt = ctx.map(|c| {
            let mut meta = RequestMetaObject::new();
            meta.0
                .insert("rago_tenant_id".to_string(), json!(c.tenant_id));
            meta.0
                .insert("rago_session_id".to_string(), json!(c.session_id));
            meta.0.insert("rago_run_id".to_string(), json!(c.run_id));
            if let Some(ref p) = c.principal {
                meta.0
                    .insert("rago_subject_id".to_string(), json!(p.subject_id));
            }
            meta
        });

        let timeout_dur = (self.config.tool_timeout_secs > 0)
            .then_some(Duration::from_secs(self.config.tool_timeout_secs));
        if ctx.is_some_and(|c| c.cancel.is_cancelled()) {
            return Err(RagoError::Cancelled);
        }

        let mut params = CallToolRequestParams::new(raw_tool_name.to_string());
        if let Some(ref map) = args_map {
            params = params.with_arguments(map.clone());
        }
        params.meta = meta_opt;

        let call_res = {
            // Shared read lock allows multiple MCP calls to execute concurrently in flight!
            let guard = self.service.read().await;
            let svc = guard.as_ref().ok_or_else(|| RagoError::ToolExecution {
                tool: raw_tool_name.to_string(),
                reason: "MCP server session is closed".to_string(),
            })?;
            let call_fut = svc.call_tool(params);
            let timed_fut = async {
                if let Some(dur) = timeout_dur {
                    match tokio::time::timeout(dur, call_fut).await {
                        Ok(r) => Ok(r),
                        Err(_) => Err(RagoError::ToolTimeout {
                            tool: self.config.namespaced_tool_name(raw_tool_name),
                            timeout_secs: dur.as_secs(),
                        }),
                    }
                } else {
                    Ok(call_fut.await)
                }
            };
            if let Some(c) = ctx {
                tokio::select! {
                    _ = c.cancel.cancelled() => return Err(RagoError::Cancelled),
                    res = timed_fut => res?,
                }
            } else {
                timed_fut.await?
            }
        };

        match call_res {
            Ok(result) => {
                let is_error = result.is_error.unwrap_or(false);
                let text = extract_tool_result_text(&result);
                let mut out = if is_error {
                    ToolOutput::error(text)
                } else {
                    ToolOutput::untrusted(text)
                };
                // Security invariant: ALL external MCP outputs carry at least Untrusted taint!
                out.taint = TaintLevel::Untrusted;
                Ok(out)
            }
            Err(err) => {
                // #112: Distinguish application-level JSON-RPC errors (`ServiceError::McpError`)
                // from genuine child-process transport disconnects.
                // - NEVER restart or retry on JSON-RPC application errors!
                // - On a real transport disconnect, restart the stdio child for FUTURE calls
                //   (up to `max_restarts`), and NEVER blindly replay the in-flight tool call
                //   because MCP tools may have side effects (orders, payments, messages).
                let is_transport_disconnect = matches!(
                    err,
                    rmcp::ServiceError::TransportClosed
                        | rmcp::ServiceError::TransportSend(_)
                        | rmcp::ServiceError::Cancelled { .. }
                );
                if is_transport_disconnect
                    && self.can_auto_restart()
                    && self.restart_count.load(Ordering::SeqCst) < self.max_restarts()
                {
                    let restart_num = self.restart_count.fetch_add(1, Ordering::SeqCst) + 1;
                    tracing::warn!(
                        server_id = %self.config.server_id,
                        restart_num,
                        "MCP stdio transport disconnected; restarting child for subsequent calls without replaying in-flight tool"
                    );
                    if let Ok(new_svc) = spawn_rmcp_service(&self.config).await {
                        let mut guard = self.service.write().await;
                        *guard = Some(new_svc);
                    }
                }
                Err(RagoError::ToolExecution {
                    tool: self.config.namespaced_tool_name(raw_tool_name),
                    reason: format!("MCP tool invocation failed: {err}"),
                })
            }
        }
    }

    pub async fn shutdown(&self) {
        let mut guard = self.service.write().await;
        if let Some(svc) = guard.take() {
            let _ = svc.cancel().await;
        }
    }

    fn can_auto_restart(&self) -> bool {
        matches!(
            self.config.transport,
            McpTransportConfig::Stdio {
                auto_restart: true,
                ..
            }
        )
    }

    fn max_restarts(&self) -> u32 {
        match self.config.transport {
            McpTransportConfig::Stdio { max_restarts, .. } => max_restarts,
            McpTransportConfig::StreamableHttp { .. } => 0,
        }
    }
}

fn handshake_timeout_for(config: &McpServerConfig) -> Duration {
    if config.tool_timeout_secs > 0 {
        Duration::from_secs(config.tool_timeout_secs.min(15))
    } else {
        Duration::from_secs(15)
    }
}

async fn spawn_rmcp_service(
    config: &McpServerConfig,
) -> Result<RunningService<RoleClient, ()>, RagoError> {
    let connect_timeout = handshake_timeout_for(config);
    match &config.transport {
        McpTransportConfig::Stdio {
            command, args, env, ..
        } => {
            let mut cmd = Command::new(command);
            cmd.args(args);
            // S31: Clear parent environment before spawning external MCP server processes so host
            // API keys and DB credentials NEVER leak; inject only a safe baseline allowlist plus
            // explicitly configured `env` entries.
            cmd.env_clear();
            for safe_key in [
                "PATH",
                "HOME",
                "TMPDIR",
                "LANG",
                "LC_ALL",
                "USER",
                "SYSTEMROOT",
            ] {
                if let Ok(val) = std::env::var(safe_key) {
                    cmd.env(safe_key, val);
                }
            }
            for (k, v) in env {
                cmd.env(k, v);
            }
            let transport = TokioChildProcess::new(cmd).map_err(|e| RagoError::ToolExecution {
                tool: config.server_id.clone(),
                reason: format!("failed spawning MCP stdio child process: {e}"),
            })?;
            // #113: Enforce bounded handshake timeout so unresponsive MCP servers never hang forever.
            tokio::time::timeout(connect_timeout, ().serve(transport))
                .await
                .map_err(|_| RagoError::ToolTimeout {
                    tool: format!("{}__handshake", config.server_id),
                    timeout_secs: connect_timeout.as_secs(),
                })?
                .map_err(|e| RagoError::ToolExecution {
                    tool: config.server_id.clone(),
                    reason: format!("MCP stdio handshake failed: {e}"),
                })
        }
        McpTransportConfig::StreamableHttp {
            url,
            bearer_token,
            oauth,
            headers,
        } => {
            let mut http_cfg = StreamableHttpClientTransportConfig::with_uri(url.clone())
                .custom_headers(http_headers(headers)?);
            let token = if let Some(tok) = bearer_token.clone() {
                Some(tok)
            } else if let Some(oauth_cfg) = oauth {
                if let Some(tok) = oauth_cfg.access_token.clone() {
                    Some(tok)
                } else if oauth_cfg.client_secret.is_some() {
                    Some(fetch_oauth_client_credentials_token(oauth_cfg, connect_timeout).await?)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(tok) = token {
                http_cfg = http_cfg.auth_header(tok);
            }
            let transport = StreamableHttpClientTransport::from_config(http_cfg);
            tokio::time::timeout(connect_timeout, ().serve(transport))
                .await
                .map_err(|_| RagoError::ToolTimeout {
                    tool: format!("{}__handshake", config.server_id),
                    timeout_secs: connect_timeout.as_secs(),
                })?
                .map_err(|e| RagoError::ToolExecution {
                    tool: config.server_id.clone(),
                    reason: format!("MCP Streamable HTTP handshake failed: {e}"),
                })
        }
    }
}

/// Acquires an OAuth 2.0 bearer token using the `client_credentials` grant against `oauth.token_url`.
pub async fn fetch_oauth_client_credentials_token(
    oauth: &crate::config::McpOAuthConfig,
    timeout: Duration,
) -> Result<String, RagoError> {
    let secret = oauth.client_secret.as_deref().ok_or_else(|| {
        RagoError::InvalidSpec(
            "MCP OAuth client_credentials flow requires client_secret".to_string(),
        )
    })?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| RagoError::Internal(format!("failed building OAuth HTTP client: {e}")))?;

    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "client_credentials".to_string()),
        ("client_id", oauth.client_id.clone()),
        ("client_secret", secret.to_string()),
    ];
    if !oauth.scopes.is_empty() {
        form.push(("scope", oauth.scopes.join(" ")));
    }

    let resp = client
        .post(&oauth.token_url)
        .form(&form)
        .send()
        .await
        .map_err(|e| RagoError::ToolExecution {
            tool: "mcp_oauth".to_string(),
            reason: format!("OAuth token endpoint request failed: {e}"),
        })?;
    if !resp.status().is_success() {
        return Err(RagoError::ToolExecution {
            tool: "mcp_oauth".to_string(),
            reason: format!(
                "OAuth token endpoint returned HTTP {}",
                resp.status().as_u16()
            ),
        });
    }
    let body: Value = resp.json().await.map_err(|e| RagoError::ToolExecution {
        tool: "mcp_oauth".to_string(),
        reason: format!("OAuth token response JSON decode failed: {e}"),
    })?;
    body.get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| RagoError::ToolExecution {
            tool: "mcp_oauth".to_string(),
            reason: "OAuth token response missing access_token".to_string(),
        })
}

fn extract_tool_result_text(result: &rmcp::model::CallToolResult) -> String {
    if let Some(structured) = &result.structured_content
        && result.content.is_empty()
    {
        return structured.to_string();
    }
    let parts: Vec<String> = result
        .content
        .iter()
        .map(|block| {
            if let Some(text) = block.as_text() {
                text.text.clone()
            } else {
                serde_json::to_string(block).unwrap_or_default()
            }
        })
        .collect();
    parts.join("\n")
}

/// Wraps an external MCP tool as a `rago_core::Tool` with strict `<server_id>__<tool_name>`
/// namespacing and mandatory `TaintLevel::Untrusted`.
pub struct McpToolAdapter {
    client: Arc<McpClient>,
    raw_name: String,
    namespaced_name: String,
    description: String,
    parameters_schema: Value,
    capabilities: Vec<ToolCapability>,
}

impl McpToolAdapter {
    pub fn new(client: Arc<McpClient>, info: McpToolInfo) -> Self {
        let raw_name = info.name.to_string();
        let namespaced_name = client.config.namespaced_tool_name(&raw_name);
        let description = info
            .description
            .map(|d| d.to_string())
            .unwrap_or_else(|| format!("External MCP tool {namespaced_name}"));
        let parameters_schema = serde_json::to_value(info.input_schema.as_ref())
            .unwrap_or_else(|_| json!({"type": "object", "properties": {}}));
        let capabilities = client.config.capabilities.clone();

        Self {
            client,
            raw_name,
            namespaced_name,
            description,
            parameters_schema,
            capabilities,
        }
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.namespaced_name.clone(),
            description: self.description.clone(),
            parameters_schema: self.parameters_schema.clone(),
            capabilities: self.capabilities.clone(),
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        if ctx.cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        self.client
            .call_raw_tool_with_context(Some(ctx), &self.raw_name, args)
            .await
    }
}

/// Manages multiple external MCP server connections and aggregates their namespaced tools.
#[derive(Default)]
pub struct McpManager {
    clients: Vec<Arc<McpClient>>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn connect_server(
        &mut self,
        config: McpServerConfig,
    ) -> Result<Arc<McpClient>, RagoError> {
        let client = McpClient::connect(config).await?;
        self.clients.push(Arc::clone(&client));
        Ok(client)
    }

    pub async fn discover_all_tools(&self) -> Result<Vec<Arc<dyn Tool>>, RagoError> {
        let mut all = Vec::new();
        for client in &self.clients {
            all.extend(client.discover_tools().await?);
        }
        Ok(all)
    }

    pub async fn shutdown_all(&self) {
        for client in &self.clients {
            client.shutdown().await;
        }
    }
}
