use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http_api_tool::read_capped;

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SNIPPET_CHARS: usize = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// A search engine behind [`WebSearchTool`]. Implement it to connect another one.
#[async_trait]
pub trait WebSearchProvider: Send + Sync {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchResult>, RagoError>;
}

/// Built-in web search tool (#155). Queries leave the system, so results are untrusted and the tool
/// needs the `network` capability.
pub struct WebSearchTool {
    provider: Arc<dyn WebSearchProvider>,
    max_results: usize,
}

impl WebSearchTool {
    pub fn new(provider: Arc<dyn WebSearchProvider>) -> Self {
        Self {
            provider,
            max_results: 5,
        }
    }

    pub fn with_max_results(mut self, max_results: usize) -> Self {
        self.max_results = max_results.clamp(1, 20);
        self
    }
}

#[derive(Deserialize)]
struct WebSearchArgs {
    query: String,
}

#[async_trait]
impl Tool for WebSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web_search".to_string(),
            description: "Searches the web and returns titles, links and short excerpts. Do not put personal data in the query.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms" }
                },
                "required": ["query"]
            }),
            capabilities: vec![ToolCapability::Network],
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        let invalid = |reason: String| RagoError::InvalidToolArgs {
            tool: "web_search".to_string(),
            reason,
        };
        let args: WebSearchArgs =
            serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(invalid("query must not be empty".to_string()));
        }
        let results = tokio::select! {
            () = ctx.cancel.cancelled() => return Err(RagoError::Cancelled),
            res = self.provider.search(query, self.max_results) => res?,
        };
        if results.is_empty() {
            return Ok(ToolOutput::untrusted("No results.".to_string()));
        }
        let mut out = String::new();
        for (idx, result) in results.iter().take(self.max_results).enumerate() {
            let snippet: String = result.snippet.chars().take(MAX_SNIPPET_CHARS).collect();
            let _ = write!(
                out,
                "{}{}. {}\n{}\n{}",
                if idx == 0 { "" } else { "\n\n" },
                idx + 1,
                result.title.trim(),
                result.url,
                snippet.trim()
            );
        }
        Ok(ToolOutput::untrusted(out))
    }
}

fn failed(reason: impl Into<String>) -> RagoError {
    RagoError::ToolExecution {
        tool: "web_search".to_string(),
        reason: reason.into(),
    }
}

fn client() -> Result<Client, RagoError> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| RagoError::Internal(format!("failed building web search client: {e}")))
}

/// Sends the request and returns the objects in the response's `results` array.
async fn fetch_results(req: reqwest::RequestBuilder) -> Result<Vec<Value>, RagoError> {
    // The URL holds the query, so it stays out of the error.
    let net = |e: reqwest::Error| failed(format!("search request failed: {}", e.without_url()));
    let resp = req.send().await.map_err(net)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(failed(format!("search service returned HTTP {status}")));
    }
    let (bytes, truncated) = read_capped(resp, MAX_RESPONSE_BYTES).await.map_err(net)?;
    if truncated {
        return Err(failed("search response is too large"));
    }
    let mut body: Value =
        serde_json::from_slice(&bytes).map_err(|_| failed("search response is not valid JSON"))?;
    match body.get_mut("results").map(Value::take) {
        Some(Value::Array(items)) => Ok(items),
        _ => Err(failed("search response has no results field")),
    }
}

fn to_results(items: &[Value], limit: usize) -> Vec<WebSearchResult> {
    let text = |item: &Value, key: &str| item[key].as_str().unwrap_or_default().to_string();
    items
        .iter()
        .map(|item| WebSearchResult {
            title: text(item, "title"),
            url: text(item, "url"),
            snippet: text(item, "content"),
        })
        .filter(|r| r.url.starts_with("http://") || r.url.starts_with("https://"))
        .take(limit)
        .collect()
}

/// Self-hosted [SearXNG](https://docs.searxng.org) instance. `json` must be listed under
/// `search.formats` in its settings.
pub struct SearxngSearch {
    client: Client,
    endpoint: Url,
}

impl SearxngSearch {
    /// `base_url` is the address of the instance, without `/search`.
    pub fn new(base_url: &str) -> Result<Self, RagoError> {
        let endpoint = Url::parse(&format!("{}/search", base_url.trim_end_matches('/')))
            .map_err(|e| RagoError::InvalidSpec(format!("invalid SearXNG url: {e}")))?;
        Ok(Self {
            client: client()?,
            endpoint,
        })
    }
}

#[async_trait]
impl WebSearchProvider for SearxngSearch {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchResult>, RagoError> {
        let req = self
            .client
            .get(self.endpoint.clone())
            .query(&[("q", query), ("format", "json")]);
        Ok(to_results(&fetch_results(req).await?, limit))
    }
}

/// [Tavily](https://docs.tavily.com) search API.
pub struct TavilySearch {
    client: Client,
    endpoint: String,
    api_key: String,
}

impl TavilySearch {
    pub fn new(api_key: impl Into<String>) -> Result<Self, RagoError> {
        Ok(Self {
            client: client()?,
            endpoint: "https://api.tavily.com/search".to_string(),
            api_key: api_key.into(),
        })
    }

    /// Uses another address, for example a proxy.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }
}

#[async_trait]
impl WebSearchProvider for TavilySearch {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchResult>, RagoError> {
        let req = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&json!({ "query": query, "max_results": limit }));
        Ok(to_results(&fetch_results(req).await?, limit))
    }
}
