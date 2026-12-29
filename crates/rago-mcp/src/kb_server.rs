use std::collections::BTreeMap;
use std::sync::Arc;

use rago_core::{RagoError, RunContext, Tool, ToolDefinition, ToolOutput};
use rago_knowledge::{KnowledgeEngine, knowledge_tools};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Pluggable outbound PII masking hook for `KbMcpServer`.
/// Allows wiring `rago_guardian::MaskVault`, Gov-VN PII detectors, or custom scrubbers
/// before returning local KB chunks to external MCP/ACP agents (`agy acp`, `claude-agent-acp`).
pub trait PiiMasker: Send + Sync {
    fn mask(&self, text: &str) -> String;
}

/// Default pass-through masker (no redaction).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpPiiMasker;

impl PiiMasker for NoOpPiiMasker {
    fn mask(&self, text: &str) -> String {
        text.to_string()
    }
}

/// Closure adapter for wiring any masking function into `KbMcpServer`.
pub struct FnPiiMasker<F>(pub F)
where
    F: Fn(&str) -> String + Send + Sync;

impl<F> PiiMasker for FnPiiMasker<F>
where
    F: Fn(&str) -> String + Send + Sync,
{
    fn mask(&self, text: &str) -> String {
        (self.0)(text)
    }
}

/// Model Context Protocol (`kb-mcp`) JSON-RPC 2.0 Server Bridge exposing `KnowledgeEngine`'s
/// 4 standard tools (`search_knowledge`, `query_knowledge_graph`, `get_document_toc`,
/// `get_document_section`) with ACL enforcement and optional outbound PII masking.
pub struct KbMcpServer {
    server_name: String,
    server_version: String,
    tools: BTreeMap<String, Arc<dyn Tool>>,
    pii_masker: Arc<dyn PiiMasker>,
}

impl KbMcpServer {
    pub fn new(engine: Arc<KnowledgeEngine>) -> Self {
        let mut tools = BTreeMap::new();
        for tool in knowledge_tools(engine) {
            let def = tool.definition();
            tools.insert(def.name, tool);
        }
        Self {
            server_name: "rago-kb-mcp".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            tools,
            pii_masker: Arc::new(NoOpPiiMasker),
        }
    }

    pub fn with_server_info(mut self, name: impl Into<String>, version: impl Into<String>) -> Self {
        self.server_name = name.into();
        self.server_version = version.into();
        self
    }

    /// Attaches an outbound `PiiMasker` so sensitive fields (e.g. CCCD, phone, email, secrets)
    /// are masked before leaving the workstation over MCP.
    pub fn with_pii_masker(mut self, masker: Arc<dyn PiiMasker>) -> Self {
        self.pii_masker = masker;
        self
    }

    /// Lists MCP tool definitions served by this `kb-mcp` instance.
    pub fn list_tools(&self) -> Vec<ToolDefinition> {
        self.tools.values().map(|t| t.definition()).collect()
    }

    /// Invokes a named KB tool directly under `ctx` and masks outbound text via `pii_masker`.
    pub async fn call_tool(
        &self,
        ctx: &RunContext,
        name: &str,
        arguments: Value,
    ) -> Result<ToolOutput, RagoError> {
        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| RagoError::ToolNotFound {
                tool: name.to_string(),
            })?;
        let mut out = tool.execute(ctx, arguments).await?;
        out.content = self.pii_masker.mask(&out.content);
        Ok(out)
    }

    /// Processes a single MCP JSON-RPC 2.0 request (`initialize`, `ping`, `tools/list`, `tools/call`).
    pub async fn handle_jsonrpc(&self, ctx: &RunContext, request: Value) -> Value {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": self.server_name,
                        "version": self.server_version
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
            "tools/list" => {
                let tools: Vec<Value> = self
                    .list_tools()
                    .into_iter()
                    .map(|def| {
                        json!({
                            "name": def.name,
                            "description": def.description,
                            "inputSchema": def.parameters_schema
                        })
                    })
                    .collect();
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": tools }
                })
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    return json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "missing required 'name' parameter" }
                    });
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.call_tool(ctx, tool_name, args).await {
                    Ok(out) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": out.content }],
                            "isError": out.is_error
                        }
                    }),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": err.to_string(),
                            "data": { "safe_code": err.safe_code() }
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("method '{}' not found", method)
                }
            }),
        }
    }

    /// Serves newline-delimited MCP JSON-RPC 2.0 requests from `reader` and writes responses to `writer`.
    pub async fn serve_stdio_lines<R, W>(
        &self,
        ctx: &RunContext,
        mut reader: R,
        mut writer: W,
    ) -> Result<(), RagoError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| RagoError::Internal(format!("kb-mcp read error: {e}")))?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {e}") }
                    });
                    let mut raw = serde_json::to_string(&err_resp)?;
                    raw.push('\n');
                    writer
                        .write_all(raw.as_bytes())
                        .await
                        .map_err(|e| RagoError::Internal(format!("kb-mcp write error: {e}")))?;
                    continue;
                }
            };
            // Notifications (requests without `id`) do not receive a response per JSON-RPC 2.0.
            if req.get("id").is_none() {
                continue;
            }
            let resp = self.handle_jsonrpc(ctx, req).await;
            let mut raw = serde_json::to_string(&resp)?;
            raw.push('\n');
            writer
                .write_all(raw.as_bytes())
                .await
                .map_err(|e| RagoError::Internal(format!("kb-mcp write error: {e}")))?;
            writer
                .flush()
                .await
                .map_err(|e| RagoError::Internal(format!("kb-mcp flush error: {e}")))?;
        }
        Ok(())
    }
}
