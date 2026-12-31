use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgPool, PgPoolOptions};

/// Built-in read-only PostgreSQL query tool (#133).
///
/// Every query runs in its own `READ ONLY` transaction with a time limit and is wrapped so that the
/// database itself stops after `max_rows`. That prevents changes, not reading: connect with a role
/// that may only `SELECT` from the tables and views the agent is allowed to see.
pub struct PostgresReadOnlyTool {
    pool: PgPool,
    name: String,
    description: String,
    max_rows: usize,
    query_timeout: Duration,
}

impl PostgresReadOnlyTool {
    pub async fn connect(url: &str) -> Result<Self, RagoError> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(url)
            .await
            .map_err(|e| RagoError::Storage(format!("failed connecting to postgres: {e}")))?;
        Ok(Self::from_pool(pool))
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            name: "sql_query_readonly".to_string(),
            description: "Executes one read-only SQL SELECT query against the configured PostgreSQL database and returns the rows as JSON. Tables and columns are listed in information_schema.columns.".to_string(),
            max_rows: 100,
            query_timeout: Duration::from_secs(15),
        }
    }

    /// Renames the tool, for agents that query more than one database.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Replaces the description, for example to tell the model which tables matter.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.max_rows = max_rows.max(1);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.query_timeout = timeout;
        self
    }

    async fn fetch(&self, query: &str, limit: usize) -> Result<Vec<Value>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        // Also stops the query on the server when the caller goes away.
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(self.query_timeout.as_millis().max(1).to_string())
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT row_to_json(rago_rows) FROM (\n{query}\n) AS rago_rows LIMIT {limit}"
        )))
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok(rows)
    }
}

#[derive(Deserialize)]
struct SqlArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for PostgresReadOnlyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "One SQL SELECT statement" },
                    "limit": { "type": "integer", "description": "Optional max rows to return" }
                },
                "required": ["query"]
            }),
            capabilities: vec![ToolCapability::ReadFs],
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        let args: SqlArgs =
            serde_json::from_value(args).map_err(|e| RagoError::InvalidToolArgs {
                tool: self.name.clone(),
                reason: e.to_string(),
            })?;
        let query = args.query.trim().trim_end_matches(';').trim_end();
        if let Err(reason) = check_postgres_select(query) {
            return Err(RagoError::PolicyDenied(format!("{}: {reason}", self.name)));
        }
        let max_rows = args
            .limit
            .map_or(self.max_rows, |l| l.clamp(1, self.max_rows));

        let timed_out = || RagoError::ToolTimeout {
            tool: self.name.clone(),
            timeout_secs: self.query_timeout.as_secs(),
        };
        // The extra second lets the server report its own timeout first.
        let deadline = self.query_timeout + Duration::from_secs(1);
        let mut rows = tokio::select! {
            () = ctx.cancel.cancelled() => return Err(RagoError::Cancelled),
            res = tokio::time::timeout(deadline, self.fetch(query, max_rows + 1)) => {
                res.map_err(|_| timed_out())?.map_err(|e| {
                    match e.as_database_error() {
                        Some(db) if db.code().as_deref() == Some("57014") => timed_out(),
                        // The model needs the message to correct its query.
                        Some(db) => RagoError::ToolExecution {
                            tool: self.name.clone(),
                            reason: db.message().to_string(),
                        },
                        None => RagoError::ToolExecution {
                            tool: self.name.clone(),
                            reason: "database connection failed".to_string(),
                        },
                    }
                })?
            }
        };
        let truncated = rows.len() > max_rows;
        rows.truncate(max_rows);
        let columns: Vec<&String> = rows
            .first()
            .and_then(Value::as_object)
            .map(|row| row.keys().collect())
            .unwrap_or_default();
        let payload = json!({
            "columns": columns,
            "row_count": rows.len(),
            "truncated": truncated,
            "rows": rows,
        });
        Ok(ToolOutput::ok(payload.to_string()))
    }
}

/// Accepts one `SELECT` or `WITH … SELECT`. The read-only transaction is what stops writes; this
/// gives the model a clear answer early and keeps out functions that reach beyond the data, such as
/// reading server files or ending other sessions.
fn check_postgres_select(sql: &str) -> Result<(), String> {
    const WRITING: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "DROP", "ALTER", "CREATE", "GRANT",
        "REVOKE", "COPY", "CALL", "INTO",
    ];
    const FUNCTIONS: &[&str] = &[
        "SET_CONFIG",
        "CURRENT_SETTING",
        "NEXTVAL",
        "SETVAL",
        "QUERY_TO_XML",
        "QUERY_TO_XMLSCHEMA",
        "QUERY_TO_XML_AND_XMLSCHEMA",
        "PG_SLEEP",
        "PG_SLEEP_FOR",
        "PG_SLEEP_UNTIL",
        "PG_TERMINATE_BACKEND",
        "PG_CANCEL_BACKEND",
        "PG_RELOAD_CONF",
        "PG_ROTATE_LOGFILE",
        "PG_NOTIFY",
        "PG_STAT_FILE",
    ];
    const FUNCTION_PREFIXES: &[&str] = &[
        "PG_READ_",
        "PG_LS_",
        "PG_ADVISORY_",
        "PG_TRY_ADVISORY_",
        "PG_LOGICAL_",
        "PG_CREATE_",
        "PG_DROP_",
        "PG_SWITCH_",
        "PG_FILE_",
        "LO_",
        "DBLINK",
    ];
    let code = sql_without_literals(sql)?.to_uppercase();
    if code.contains(';') {
        return Err("only one statement is allowed".to_string());
    }
    let words = || {
        code.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .filter(|w| !w.is_empty())
    };
    if !matches!(words().next(), Some("SELECT" | "WITH")) {
        return Err("only SELECT and WITH ... SELECT queries are allowed".to_string());
    }
    for word in words() {
        if WRITING.contains(&word) {
            return Err(format!("{word} is not allowed in a read-only query"));
        }
        let end = word.as_ptr() as usize - code.as_ptr() as usize + word.len();
        let is_call = code[end..].trim_start().starts_with('(');
        if is_call
            && (FUNCTIONS.contains(&word) || FUNCTION_PREFIXES.iter().any(|p| word.starts_with(p)))
        {
            return Err(format!("function {} is not allowed", word.to_lowercase()));
        }
    }
    Ok(())
}

/// Blanks out comments and string constants the way PostgreSQL reads them, so that nothing can hide
/// inside what merely looks like a string. Quoted identifiers stay, because `"pg_sleep"(9)` is a
/// call too.
fn sql_without_literals(sql: &str) -> Result<String, String> {
    let unterminated = || "unterminated string or comment".to_string();
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if rest.starts_with("/*") {
            let mut depth = 0usize;
            loop {
                if rest.starts_with("/*") {
                    depth += 1;
                    rest = &rest[2..];
                } else if rest.starts_with("*/") {
                    depth -= 1;
                    rest = &rest[2..];
                    if depth == 0 {
                        break;
                    }
                } else {
                    let skip = rest.chars().next().ok_or_else(unterminated)?.len_utf8();
                    rest = &rest[skip..];
                }
            }
            out.push(' ');
        } else if c == '\'' || c == '"' {
            let last_word = out
                .rsplit(|p: char| !(p.is_alphanumeric() || p == '_' || p == '$' || p == '&'))
                .next()
                .unwrap_or_default();
            // `\` escapes a quote only after the prefix E.
            let backslash = c == '\'' && last_word.eq_ignore_ascii_case("e");
            if last_word.eq_ignore_ascii_case("u&") {
                return Err("U& strings are not allowed".to_string());
            }
            rest = &rest[1..];
            loop {
                let next = rest.chars().next().ok_or_else(unterminated)?;
                rest = &rest[next.len_utf8()..];
                if next == '\\' && backslash {
                    let escaped = rest.chars().next().ok_or_else(unterminated)?;
                    rest = &rest[escaped.len_utf8()..];
                } else if next == c {
                    if !rest.starts_with(c) {
                        break;
                    }
                    rest = &rest[1..];
                } else if c == '"' {
                    out.push(next);
                }
            }
            out.push(' ');
        } else if c == '$'
            && !out.ends_with(|p: char| p.is_alphanumeric() || p == '_' || p == '$')
            && let Some(tag) = dollar_tag(rest)
        {
            let body = &rest[tag.len()..];
            let end = body.find(tag).ok_or_else(unterminated)?;
            rest = &body[end + tag.len()..];
            out.push(' ');
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(out)
}

/// The opening `$tag$` of a dollar-quoted string at the start of `text`.
fn dollar_tag(text: &str) -> Option<&str> {
    let end = text[1..].find('$')? + 1;
    let tag = &text[1..end];
    let valid = !tag.starts_with(|c: char| c.is_ascii_digit())
        && tag.chars().all(|c| c.is_alphanumeric() || c == '_');
    valid.then_some(&text[..=end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_queries() {
        for sql in [
            "SELECT * FROM orders WHERE note = 'please; delete this' ORDER BY updated_at",
            "with t as (select 1 as x) select x from t",
            "SELECT 'it''s', E'a\\'b', $$update$$, $q$drop $$ table$q$ FROM t -- delete",
            "SELECT /* update /* nested */ still */ 1",
            "SELECT lo_trinh, lo_hang FROM chuyen_xe",
            "SELECT \"Họ tên\", lower(ten) FROM khách_hàng WHERE id = $1",
        ] {
            assert_eq!(check_postgres_select(sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn rejects_writes_and_hidden_calls() {
        for sql in [
            "",
            "DELETE FROM t",
            "EXPLAIN ANALYZE SELECT 1",
            "SELECT 1; DELETE FROM t",
            "SELECT * INTO copy_of_t FROM t",
            "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT \"pg_sleep\"(100)",
            "SELECT pg_catalog . pg_sleep (100)",
            "SELECT E'\\'', pg_sleep(100) --'",
            "SELECT $$'$$, pg_sleep(100) --'",
            "SELECT 1 AS \"'\", pg_sleep(100) --'",
            "SELECT '/*', pg_sleep(100) --*/",
            "SELECT U&\"pg\\005fsleep\"(100)",
            "SELECT * FROM dblink('host=x', 'DELETE FROM t') AS d(x int)",
            "SELECT 'open",
        ] {
            assert!(check_postgres_select(sql).is_err(), "{sql}");
        }
    }
}
