use std::collections::{BTreeMap, HashMap};

use rago_core::{RagoError, ToolCapability};
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

/// OAuth 2.0 client configuration for remote Streamable HTTP MCP servers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpOAuthConfig {
    pub client_id: String,
    /// Optional OAuth 2.0 client secret enabling `grant_type=client_credentials` token acquisition.
    #[serde(default, skip_serializing)]
    pub client_secret: Option<String>,
    pub token_url: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Pre-authorized or cached bearer access token (resolved securely at runtime).
    #[serde(default)]
    pub access_token: Option<String>,
}

impl std::fmt::Debug for McpOAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_url", &self.token_url)
            .field("scopes", &self.scopes)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Transport configuration for connecting to an external MCP server via `rmcp`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default = "default_true")]
        auto_restart: bool,
        #[serde(default = "default_max_restarts")]
        max_restarts: u32,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        bearer_token: Option<String>,
        #[serde(default)]
        oauth: Option<McpOAuthConfig>,
        /// Extra headers sent with every request, for servers and API gateways that expect
        /// something else than a bearer token (#154).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

/// Prints the names of environment variables and headers, never their values.
impl std::fmt::Debug for McpTransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                auto_restart,
                max_restarts,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("auto_restart", auto_restart)
                .field("max_restarts", max_restarts)
                .finish(),
            Self::StreamableHttp {
                url,
                bearer_token,
                oauth,
                headers,
            } => f
                .debug_struct("StreamableHttp")
                .field("url", url)
                .field("bearer_token", &bearer_token.as_ref().map(|_| "[REDACTED]"))
                .field("oauth", oauth)
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_max_restarts() -> u32 {
    3
}

/// Configuration for a single external MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Unique server namespace prefix (exposed tools become `<server_id>__<tool_name>`).
    pub server_id: String,
    pub transport: McpTransportConfig,
    /// Capabilities assigned to tools exposed by this server (defaults to `[Network]`).
    #[serde(default = "default_mcp_capabilities")]
    pub capabilities: Vec<ToolCapability>,
    /// Per-tool call timeout in seconds (default `60`). Set `0` to disable.
    #[serde(default = "default_tool_timeout_secs")]
    pub tool_timeout_secs: u64,
}

fn default_mcp_capabilities() -> Vec<ToolCapability> {
    vec![ToolCapability::Network]
}

fn default_tool_timeout_secs() -> u64 {
    60
}

impl McpServerConfig {
    pub fn stdio(
        server_id: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            transport: McpTransportConfig::Stdio {
                command: command.into(),
                args,
                env: BTreeMap::new(),
                auto_restart: true,
                max_restarts: 3,
            },
            capabilities: default_mcp_capabilities(),
            tool_timeout_secs: default_tool_timeout_secs(),
        }
    }

    pub fn streamable_http(server_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            transport: McpTransportConfig::StreamableHttp {
                url: url.into(),
                bearer_token: None,
                oauth: None,
                headers: BTreeMap::new(),
            },
            capabilities: default_mcp_capabilities(),
            tool_timeout_secs: default_tool_timeout_secs(),
        }
    }

    /// Adds a header to every request of a Streamable HTTP connection (#154). Has no effect on stdio.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        if let McpTransportConfig::StreamableHttp { headers, .. } = &mut self.transport {
            headers.insert(name.into(), value.into());
        }
        self
    }

    pub fn with_tool_timeout_secs(mut self, secs: u64) -> Self {
        self.tool_timeout_secs = secs;
        self
    }

    pub fn validate(&self) -> Result<(), RagoError> {
        if self.server_id.trim().is_empty()
            || !self
                .server_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(RagoError::InvalidSpec(format!(
                "invalid MCP server_id '{}': must be non-empty alphanumeric/hyphen/underscore",
                self.server_id
            )));
        }
        match &self.transport {
            McpTransportConfig::Stdio { command, .. } => {
                if command.trim().is_empty() {
                    return Err(RagoError::InvalidSpec(
                        "MCP stdio transport requires a non-empty command".to_string(),
                    ));
                }
            }
            McpTransportConfig::StreamableHttp {
                url,
                oauth,
                headers,
                ..
            } => {
                http_headers(headers)?;
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(RagoError::InvalidSpec(format!(
                        "MCP Streamable HTTP url must start with http:// or https://, got '{url}'"
                    )));
                }
                if let Some(cfg) = oauth
                    && (cfg.client_id.trim().is_empty() || cfg.token_url.trim().is_empty())
                {
                    return Err(RagoError::InvalidSpec(
                        "MCP OAuth 2.0 config requires non-empty client_id and token_url"
                            .to_string(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Formats the namespaced tool identifier `<server_id>__<tool_name>`.
    pub fn namespaced_tool_name(&self, raw_tool_name: &str) -> String {
        format!("{}__{}", self.server_id, raw_tool_name)
    }
}

/// Parses configured headers. Errors name the header but never show its value.
pub(crate) fn http_headers(
    headers: &BTreeMap<String, String>,
) -> Result<HashMap<HeaderName, HeaderValue>, RagoError> {
    headers
        .iter()
        .map(|(name, value)| {
            let invalid = || RagoError::InvalidSpec(format!("invalid MCP header '{name}'"));
            let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
            let mut value = HeaderValue::from_str(value).map_err(|_| invalid())?;
            value.set_sensitive(true);
            Ok((key, value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stdio_and_streamable_http_configs() {
        let stdio = McpServerConfig::stdio("docs", "python3", vec!["server.py".to_string()]);
        assert!(stdio.validate().is_ok());
        assert_eq!(stdio.namespaced_tool_name("search"), "docs__search");

        let http = McpServerConfig::streamable_http("remote", "https://mcp.example.com/mcp");
        assert!(http.validate().is_ok());

        let bad_id = McpServerConfig::stdio("bad id!", "echo", vec![]);
        assert!(bad_id.validate().is_err());

        let bad_url = McpServerConfig::streamable_http("remote", "ftp://invalid");
        assert!(bad_url.validate().is_err());
    }

    #[test]
    fn custom_headers_are_checked_and_never_printed() {
        let cfg = McpServerConfig::streamable_http("remote", "https://mcp.example.com/mcp")
            .with_header("X-Api-Key", "super-secret-header");
        assert!(cfg.validate().is_ok());
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("X-Api-Key"));
        assert!(!dbg.contains("super-secret-header"));

        for (name, value) in [("bad name", "x"), ("X-Ok", "line\nbreak")] {
            let err = McpServerConfig::streamable_http("remote", "https://mcp.example.com/mcp")
                .with_header(name, value)
                .validate()
                .unwrap_err();
            assert!(!err.to_string().contains(value) || name == "bad name");
        }
    }

    #[test]
    fn oauth_debug_redacts_access_token() {
        let oauth = McpOAuthConfig {
            client_id: "client-1".to_string(),
            client_secret: Some("super-secret-client-secret".to_string()),
            token_url: "https://auth.example.com/token".to_string(),
            scopes: vec!["mcp:read".to_string()],
            access_token: Some("super-secret-oauth-token".to_string()),
        };
        let dbg = format!("{oauth:?}");
        assert!(!dbg.contains("super-secret-oauth-token"));
        assert!(!dbg.contains("super-secret-client-secret"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
