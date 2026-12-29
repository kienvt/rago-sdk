use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{Column, Row, TypeInfo};

use crate::jail::WorkspaceJail;

/// Validates that a SQL statement is strictly read-only (`SELECT` / `WITH ... SELECT` / `EXPLAIN`)
/// and contains no mutating/DDL/ATTACH/PRAGMA statements or stacked `;` multi-statements.
pub fn is_read_only_sql(sql: &str) -> bool {
    let trimmed = strip_sql_comments(sql)
        .trim()
        .trim_end_matches(';')
        .trim()
        .to_string();
    if trimmed.is_empty() {
        return false;
    }
    // Reject stacked queries (any semicolon outside single-quoted string literals).
    if contains_unquoted_semicolon(&trimmed) {
        return false;
    }

    let upper = strip_single_quoted_literals(&trimmed).to_ascii_uppercase();
    let first_word = upper.split_whitespace().next().unwrap_or_default();
    if !matches!(first_word, "SELECT" | "WITH" | "EXPLAIN") {
        return false;
    }

    const FORBIDDEN_KEYWORDS: &[&str] = &[
        "INSERT",
        "UPDATE",
        "DELETE",
        "DROP",
        "ALTER",
        "CREATE",
        "REPLACE",
        "ATTACH",
        "DETACH",
        "PRAGMA",
        "VACUUM",
        "REINDEX",
        "TRUNCATE",
        "GRANT",
        "REVOKE",
        "COMMIT",
        "ROLLBACK",
        "BEGIN",
        "SAVEPOINT",
        "LOAD_EXTENSION",
    ];
    for tok in upper.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if FORBIDDEN_KEYWORDS.contains(&tok) {
            return false;
        }
    }
    true
}

fn strip_sql_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    while i < chars.len() {
        if !in_single && i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] == '-' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if !in_single && i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            out.push(' ');
            continue;
        }
        if chars[i] == '\'' {
            in_single = !in_single;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn contains_unquoted_semicolon(sql: &str) -> bool {
    let mut in_single = false;
    for ch in sql.chars() {
        if ch == '\'' {
            in_single = !in_single;
        } else if ch == ';' && !in_single {
            return true;
        }
    }
    false
}

fn strip_single_quoted_literals(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_single = false;
    for ch in sql.chars() {
        if ch == '\'' {
            in_single = !in_single;
            out.push(' ');
        } else if !in_single {
            out.push(ch);
        }
    }
    out
}

/// Built-in read-only SQLite query tool enforcing OS/driver `read_only(true)` + SQL statement guard
/// + bounded row limits.
pub struct SqlReadOnlyTool {
    pool: SqlitePool,
    max_rows: usize,
    query_timeout: Duration,
}

impl SqlReadOnlyTool {
    /// Opens an existing SQLite database file strictly in read-only mode (`read_only(true)`).
    pub async fn open_sqlite_file(path: impl Into<PathBuf>) -> Result<Self, RagoError> {
        let opts = SqliteConnectOptions::new()
            .filename(path.into())
            .read_only(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .map_err(|e| RagoError::Storage(format!("failed opening read-only sqlite: {e}")))?;
        Ok(Self {
            pool,
            max_rows: 100,
            query_timeout: Duration::from_secs(15),
        })
    }

    pub fn from_pool(pool: SqlitePool) -> Self {
        Self {
            pool,
            max_rows: 100,
            query_timeout: Duration::from_secs(15),
        }
    }

    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows.max(1);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.query_timeout = timeout;
        self
    }
}

#[derive(Deserialize)]
struct SqlArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for SqlReadOnlyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "sql_query_readonly".to_string(),
            description: "Executes a read-only SQL SELECT query against the configured SQLite database and returns structured JSON rows.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Read-only SQL SELECT statement" },
                    "limit": { "type": "integer", "description": "Optional max rows to return" }
                },
                "required": ["query"]
            }),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        if ctx.cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        let parsed: SqlArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "sql_query_readonly".to_string(),
                reason: e.to_string(),
            })?;

        if !is_read_only_sql(&parsed.query) {
            return Err(RagoError::PolicyDenied(
                "sql_query_readonly only permits single read-only SELECT/WITH/EXPLAIN queries"
                    .to_string(),
            ));
        }

        let cap = parsed
            .limit
            .map(|l| l.min(self.max_rows).max(1))
            .unwrap_or(self.max_rows);

        let rows = tokio::time::timeout(
            self.query_timeout,
            sqlx::query(sqlx::AssertSqlSafe(parsed.query)).fetch_all(&self.pool),
        )
        .await
        .map_err(|_| RagoError::ToolTimeout {
            tool: "sql_query_readonly".to_string(),
            timeout_secs: self.query_timeout.as_secs(),
        })?
        .map_err(|e| RagoError::ToolExecution {
            tool: "sql_query_readonly".to_string(),
            reason: e.to_string(),
        })?;

        let truncated = rows.len() > cap;
        let columns: Vec<String> = rows
            .first()
            .map(|r| r.columns().iter().map(|c| c.name().to_string()).collect())
            .unwrap_or_default();

        let mut json_rows = Vec::with_capacity(rows.len().min(cap));
        for row in rows.into_iter().take(cap) {
            let mut obj = Map::new();
            for (idx, col) in row.columns().iter().enumerate() {
                let type_name = col.type_info().name();
                let val = match type_name {
                    "INTEGER" | "INT" | "BIGINT" => row
                        .try_get::<Option<i64>, _>(idx)
                        .ok()
                        .flatten()
                        .map_or(Value::Null, |v| json!(v)),
                    "REAL" | "FLOAT" | "DOUBLE" => row
                        .try_get::<Option<f64>, _>(idx)
                        .ok()
                        .flatten()
                        .map_or(Value::Null, |v| json!(v)),
                    "BOOLEAN" | "BOOL" => row
                        .try_get::<Option<bool>, _>(idx)
                        .ok()
                        .flatten()
                        .map_or(Value::Null, Value::Bool),
                    _ => row
                        .try_get::<Option<String>, _>(idx)
                        .ok()
                        .flatten()
                        .map_or(Value::Null, Value::String),
                };
                obj.insert(col.name().to_string(), val);
            }
            json_rows.push(Value::Object(obj));
        }

        let payload = json!({
            "columns": columns,
            "row_count": json_rows.len(),
            "truncated": truncated,
            "rows": json_rows,
        });
        Ok(ToolOutput::ok(payload.to_string()))
    }
}

/// Configuration for `HttpFetchTool` enforcing host allowlist, no-redirect, timeout, and size cap.
#[derive(Debug, Clone)]
pub struct HttpFetchConfig {
    /// Explicit host allowlist (e.g. `["api.example.com", "127.0.0.1"]`). Empty list denies all hosts!
    pub allowed_hosts: Vec<String>,
    pub timeout: Duration,
    pub max_body_bytes: usize,
    pub allow_post: bool,
}

impl Default for HttpFetchConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            timeout: Duration::from_secs(20),
            max_body_bytes: 65_536,
            allow_post: false,
        }
    }
}

/// Built-in allowlisted HTTP API tool (no redirects, size-capped, always `TaintLevel::Untrusted`).
pub struct HttpFetchTool {
    client: Client,
    config: HttpFetchConfig,
}

impl HttpFetchTool {
    pub fn new(config: HttpFetchConfig) -> Result<Self, RagoError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(config.timeout)
            .build()
            .map_err(|e| RagoError::Internal(format!("failed initializing HttpFetchTool: {e}")))?;
        Ok(Self { client, config })
    }

    fn is_host_allowed(&self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_lower = host.to_ascii_lowercase();
        self.config.allowed_hosts.iter().any(|allowed| {
            let a = allowed.trim().to_ascii_lowercase();
            a == "*" || a == host_lower || (a.starts_with("*.") && host_lower.ends_with(&a[1..]))
        })
    }
}

#[derive(Deserialize)]
struct HttpFetchArgs {
    url: String,
    #[serde(default = "default_get")]
    method: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: Option<Value>,
}

fn default_get() -> String {
    "GET".to_string()
}

#[async_trait]
impl Tool for HttpFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "http_fetch".to_string(),
            description: "Fetches data from an allowlisted HTTP(S) API endpoint without following redirects. Output is tagged as Untrusted.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "method": { "type": "string", "enum": ["GET", "POST"] },
                    "headers": { "type": "object", "additionalProperties": { "type": "string" } },
                    "body": {}
                },
                "required": ["url"]
            }),
            capabilities: vec![ToolCapability::Network],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        if ctx.cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        let parsed: HttpFetchArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "http_fetch".to_string(),
                reason: e.to_string(),
            })?;

        let url = reqwest::Url::parse(&parsed.url).map_err(|e| RagoError::InvalidToolArgs {
            tool: "http_fetch".to_string(),
            reason: format!("invalid url: {e}"),
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(RagoError::PolicyDenied(
                "http_fetch only allows http:// and https:// URLs".to_string(),
            ));
        }
        if !self.is_host_allowed(&url) {
            return Err(RagoError::PolicyDenied(format!(
                "host '{}' is not in HttpFetchTool allowlist",
                url.host_str().unwrap_or_default()
            )));
        }

        let method = parsed.method.to_ascii_uppercase();
        let mut req = match method.as_str() {
            "GET" => self.client.get(url),
            "POST" if self.config.allow_post => self.client.post(url),
            "POST" => {
                return Err(RagoError::PolicyDenied(
                    "POST requests are disabled in this HttpFetchTool configuration".to_string(),
                ));
            }
            other => {
                return Err(RagoError::InvalidToolArgs {
                    tool: "http_fetch".to_string(),
                    reason: format!("unsupported HTTP method '{other}'"),
                });
            }
        };
        for (k, v) in &parsed.headers {
            req = req.header(k, v);
        }
        if let Some(body) = parsed.body {
            req = req.json(&body);
        }

        let resp = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(RagoError::Cancelled),
            res = req.send() => res.map_err(|e| RagoError::ToolExecution {
                tool: "http_fetch".to_string(),
                reason: format!("HTTP request failed: {e}"),
            })?,
        };

        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| RagoError::ToolExecution {
            tool: "http_fetch".to_string(),
            reason: format!("failed reading HTTP body: {e}"),
        })?;
        let truncated = bytes.len() > self.config.max_body_bytes;
        let slice = &bytes[..bytes.len().min(self.config.max_body_bytes)];
        let text = String::from_utf8_lossy(slice).into_owned();

        let out = json!({
            "status": status,
            "truncated": truncated,
            "body": text,
        });
        Ok(ToolOutput::untrusted(out.to_string()))
    }
}

/// Built-in Workspace-jailed CSV inspection tool supporting `schema`, `head`, and `filter` queries.
pub struct CsvInspectTool {
    jail: Arc<WorkspaceJail>,
    max_rows: usize,
}

impl CsvInspectTool {
    pub fn new(jail: Arc<WorkspaceJail>) -> Self {
        Self {
            jail,
            max_rows: 100,
        }
    }

    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows.max(1);
        self
    }
}

#[derive(Deserialize)]
struct CsvArgs {
    path: String,
    #[serde(default = "default_csv_action")]
    action: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    column: Option<String>,
    #[serde(default)]
    contains: Option<String>,
}

fn default_csv_action() -> String {
    "head".to_string()
}

#[async_trait]
impl Tool for CsvInspectTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "csv_inspect".to_string(),
            description: "Inspects a workspace CSV file (schema, head rows, or case-insensitive column substring filter) inside WorkspaceJail.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path to CSV file" },
                    "action": { "type": "string", "enum": ["schema", "head", "filter"] },
                    "limit": { "type": "integer", "description": "Max rows to return" },
                    "column": { "type": "string", "description": "Column name for action=filter" },
                    "contains": { "type": "string", "description": "Substring filter for action=filter" }
                },
                "required": ["path"]
            }),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        if ctx.cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        let parsed: CsvArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: "csv_inspect".to_string(),
                reason: e.to_string(),
            })?;

        let resolved = self.jail.resolve_existing(&parsed.path)?;
        let raw =
            tokio::fs::read_to_string(&resolved)
                .await
                .map_err(|e| RagoError::ToolExecution {
                    tool: "csv_inspect".to_string(),
                    reason: format!("failed reading CSV file: {e}"),
                })?;

        let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
        let Some(header_line) = lines.next() else {
            return Ok(ToolOutput::ok(
                json!({"columns": [], "total_rows": 0, "rows": []}).to_string(),
            ));
        };
        let headers = parse_csv_row(header_line);
        let cap = parsed
            .limit
            .map(|l| l.min(self.max_rows).max(1))
            .unwrap_or(20.min(self.max_rows));

        let mut total_rows = 0usize;
        let mut matched_rows: Vec<Value> = Vec::new();
        let filter_col_idx = parsed
            .column
            .as_deref()
            .and_then(|name| headers.iter().position(|h| h.eq_ignore_ascii_case(name)));
        let needle = parsed.contains.as_deref().map(str::to_lowercase);

        for line in lines {
            total_rows += 1;
            if parsed.action == "schema" {
                continue;
            }
            let cells = parse_csv_row(line);
            if parsed.action == "filter" {
                let Some(idx) = filter_col_idx else {
                    return Err(RagoError::InvalidToolArgs {
                        tool: "csv_inspect".to_string(),
                        reason: "action=filter requires a valid 'column' matching CSV headers"
                            .to_string(),
                    });
                };
                let cell = cells.get(idx).map(String::as_str).unwrap_or_default();
                if let Some(ref n) = needle
                    && !cell.to_lowercase().contains(n)
                {
                    continue;
                }
            }
            if matched_rows.len() < cap {
                let mut obj = Map::new();
                for (i, h) in headers.iter().enumerate() {
                    obj.insert(
                        h.clone(),
                        Value::String(cells.get(i).cloned().unwrap_or_default()),
                    );
                }
                matched_rows.push(Value::Object(obj));
            }
        }

        let payload = json!({
            "columns": headers,
            "total_rows": total_rows,
            "returned_rows": matched_rows.len(),
            "rows": matched_rows,
        });
        Ok(ToolOutput::ok(payload.to_string()))
    }
}

fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' && current.is_empty() {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    fields.push(current.trim().to_string());
    fields
}
