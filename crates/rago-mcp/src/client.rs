use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use rmcp::model::{CallToolRequestParams, Tool as McpToolInfo};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::{McpServerConfig, McpTransportConfig};

/// Managed connection to a single external MCP server via official `rmcp`.
/// Automatically supervises and restarts crashed `stdio` child processes up to `max_restarts`.
pub struct McpClient {
    config: McpServerConfig,
    service: Mutex<Option<RunningService<RoleClient, ()>>>,
    restart_count: AtomicU32,
}

impl McpClient {
    /// Connects to the MCP server configured in `config` and completes the MCP `initialize` handshake.
    pub async fn connect(config: McpServerConfig) -> Result<Arc<Self>, RagoError> {
        config.validate()?;
        let running = spawn_rmcp_service(&config).await?;
        Ok(Arc::new(Self {
            config,
            service: Mutex::new(Some(running)),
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
        let guard = self.service.lock().await;
        let svc = guard.as_ref().ok_or_else(|| RagoError::ToolExecution {
            tool: self.config.server_id.clone(),
            reason: "MCP client is not connected".to_string(),
        })?;
        svc.list_all_tools()
            .await
            .map_err(|e| RagoError::ToolExecution {
                tool: self.config.server_id.clone(),
                reason: format!("MCP tools/list failed: {e}"),
            })
    }

    /// Invokes a remote/stdio MCP tool by its raw tool name.
    /// If a `stdio` child process crashed and `auto_restart` is enabled, restarts the process
    /// with bounded backoff and retries the call transparently.
    pub async fn call_raw_tool(
        &self,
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

        let mut attempt = 0u32;
        loop {
            let mut params = CallToolRequestParams::new(raw_tool_name.to_string());
            if let Some(ref map) = args_map {
                params = params.with_arguments(map.clone());
            }

            let call_res = {
                let guard = self.service.lock().await;
                let svc = guard.as_ref().ok_or_else(|| RagoError::ToolExecution {
                    tool: raw_tool_name.to_string(),
                    reason: "MCP server session is closed".to_string(),
                })?;
                svc.call_tool(params).await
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
                    return Ok(out);
                }
                Err(err) => {
                    if self.can_auto_restart() && attempt < self.max_restarts() {
                        attempt += 1;
                        self.restart_count.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!(
                            server_id = %self.config.server_id,
                            attempt,
                            "MCP stdio process failed; attempting supervised restart"
                        );
                        tokio::time::sleep(Duration::from_millis(50 * u64::from(attempt))).await;
                        let new_svc = spawn_rmcp_service(&self.config).await?;
                        let mut guard = self.service.lock().await;
                        *guard = Some(new_svc);
                        continue;
                    }
                    return Err(RagoError::ToolExecution {
                        tool: self.config.namespaced_tool_name(raw_tool_name),
                        reason: format!("MCP tool invocation failed: {err}"),
                    });
                }
            }
        }
    }

    pub async fn shutdown(&self) {
        let mut guard = self.service.lock().await;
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

async fn spawn_rmcp_service(
    config: &McpServerConfig,
) -> Result<RunningService<RoleClient, ()>, RagoError> {
    match &config.transport {
        McpTransportConfig::Stdio {
            command, args, env, ..
        } => {
            let mut cmd = Command::new(command);
            cmd.args(args);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let transport = TokioChildProcess::new(cmd).map_err(|e| RagoError::ToolExecution {
                tool: config.server_id.clone(),
                reason: format!("failed spawning MCP stdio child process: {e}"),
            })?;
            ().serve(transport)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: config.server_id.clone(),
                    reason: format!("MCP stdio handshake failed: {e}"),
                })
        }
        McpTransportConfig::StreamableHttp {
            url,
            bearer_token,
            oauth,
        } => {
            let mut http_cfg = StreamableHttpClientTransportConfig::with_uri(url.clone());
            let token = bearer_token
                .clone()
                .or_else(|| oauth.as_ref().and_then(|o| o.access_token.clone()));
            if let Some(tok) = token {
                http_cfg = http_cfg.auth_header(tok);
            }
            let transport = StreamableHttpClientTransport::from_config(http_cfg);
            ().serve(transport)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: config.server_id.clone(),
                    reason: format!("MCP Streamable HTTP handshake failed: {e}"),
                })
        }
    }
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
        self.client.call_raw_tool(&self.raw_name, args).await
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
