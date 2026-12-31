use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use rago_core::{
    RagoError, RunContext, TaintLevel, Tool, ToolCapability, ToolDefinition, ToolOutput,
};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Where an argument goes in the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpParamLocation {
    Path,
    Query,
    Body,
}

/// One argument the model fills in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpParamSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// JSON Schema type: `string`, `integer`, `number`, `boolean`, `array` or `object`.
    #[serde(default = "default_param_type", rename = "type")]
    pub param_type: String,
    #[serde(default)]
    pub required: bool,
    /// Defaults to the path when `{name}` appears in the URL, otherwise to the query string for
    /// `GET`/`DELETE` and to the JSON body for other methods.
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
    pub location: Option<HttpParamLocation>,
    #[serde(default, rename = "enum", skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

fn default_param_type() -> String {
    "string".to_string()
}

/// Describes one HTTP API endpoint as a tool of its own, so that it can be declared in YAML, JSON
/// or TOML instead of being written in Rust (#153).
///
/// The host comes from the configuration and the model cannot change it. Header values may contain
/// `${ENV_VAR}`, read once when the tool is built, and `{tenant_id}`, `{subject_id}`,
/// `{session_id}` or `{run_id}`, filled in for every call; a header that needs an unknown subject
/// is left out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpApiToolSpec {
    pub name: String,
    pub description: String,
    #[serde(default = "default_method")]
    pub method: String,
    /// For example `https://api.example.com/orders/{order_id}?expand=items`.
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub parameters: Vec<HttpParamSpec>,
    /// Constant fields added to the JSON body.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub body: Map<String, Value>,
    /// JSON Pointer (such as `/data/items`) selecting the part of the response the model sees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_pointer: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
    /// Defaults to `[network]` for `GET` and `[network, external_write]` for other methods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<ToolCapability>>,
}

fn default_method() -> String {
    "GET".to_string()
}

fn default_timeout_secs() -> u64 {
    20
}

fn default_max_response_bytes() -> usize {
    65_536
}

impl std::fmt::Debug for HttpApiToolSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpApiToolSpec")
            .field("name", &self.name)
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("parameters", &self.parameters)
            .finish_non_exhaustive()
    }
}

/// Tool built from an [`HttpApiToolSpec`]. Redirects are not followed and responses are untrusted.
pub struct HttpApiTool {
    spec: HttpApiToolSpec,
    client: Client,
    method: Method,
    origin: Url,
    path_segments: Vec<String>,
    headers: Vec<(HeaderName, String)>,
}

impl HttpApiTool {
    pub fn new(spec: HttpApiToolSpec) -> Result<Self, RagoError> {
        let invalid =
            |reason: String| RagoError::InvalidSpec(format!("http tool '{}': {reason}", spec.name));
        if spec.name.is_empty()
            || spec.name.len() > 64
            || !spec
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(invalid(
                "name must be 1 to 64 letters, digits, '_' or '-'".to_string(),
            ));
        }
        let method = match spec.method.to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "PATCH" => Method::PATCH,
            "DELETE" => Method::DELETE,
            other => return Err(invalid(format!("unsupported method '{other}'"))),
        };

        let (address, query) = match spec.url.split_once('?') {
            Some((address, query)) => (address, Some(query)),
            None => (spec.url.as_str(), None),
        };
        let (scheme, rest) = address
            .split_once("://")
            .ok_or_else(|| invalid("url must start with http:// or https://".to_string()))?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        if host.contains(['{', '}', '@']) || query.is_some_and(|q| q.contains(['{', '}'])) {
            return Err(invalid(
                "only the path of the url may contain {placeholders}".to_string(),
            ));
        }
        let mut origin = Url::parse(&format!("{scheme}://{host}"))
            .map_err(|e| invalid(format!("invalid url: {e}")))?;
        if !matches!(origin.scheme(), "http" | "https") {
            return Err(invalid(
                "url must start with http:// or https://".to_string(),
            ));
        }
        origin.set_query(query);
        if path.contains('%') {
            return Err(invalid(
                "write the path of the url without percent-encoding".to_string(),
            ));
        }
        let path_segments: Vec<String> = if path.is_empty() {
            Vec::new()
        } else {
            path.split('/').map(ToOwned::to_owned).collect()
        };

        let mut names = BTreeSet::new();
        for param in &spec.parameters {
            if !names.insert(param.name.as_str()) {
                return Err(invalid(format!("duplicate parameter '{}'", param.name)));
            }
            let in_path = path.contains(&format!("{{{}}}", param.name));
            let location = location_of(param, path, &method);
            if in_path != (location == HttpParamLocation::Path) {
                return Err(invalid(format!(
                    "parameter '{}' must be in the path exactly when the url contains {{{}}}",
                    param.name, param.name
                )));
            }
            if in_path && !param.required && param.default.is_none() {
                return Err(invalid(format!(
                    "path parameter '{}' must be required or have a default",
                    param.name
                )));
            }
        }
        for placeholder in placeholders(path) {
            if !names.contains(placeholder) {
                return Err(invalid(format!(
                    "url contains {{{placeholder}}} but no such parameter is declared"
                )));
            }
        }

        let mut headers = Vec::with_capacity(spec.headers.len());
        for (name, value) in &spec.headers {
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid(format!("invalid header name '{name}'")))?;
            headers.push((parsed, expand_env(value).map_err(invalid)?));
        }

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(spec.timeout_secs.max(1)))
            .build()
            .map_err(|e| RagoError::Internal(format!("failed building http tool client: {e}")))?;
        Ok(Self {
            spec,
            client,
            method,
            origin,
            path_segments,
            headers,
        })
    }

    pub fn from_yaml_str(yaml: &str) -> Result<Self, RagoError> {
        Self::new(serde_yaml_ng::from_str(yaml)?)
    }

    fn invalid_args(&self, reason: impl Into<String>) -> RagoError {
        RagoError::InvalidToolArgs {
            tool: self.spec.name.clone(),
            reason: reason.into(),
        }
    }

    fn url_and_body(&self, args: &Map<String, Value>) -> Result<(Url, Option<Value>), RagoError> {
        let mut path_values: BTreeMap<&str, String> = BTreeMap::new();
        let mut query: Vec<(&str, String)> = Vec::new();
        let mut body = self.spec.body.clone();
        let path = self.path_segments.join("/");
        for param in &self.spec.parameters {
            let value = args
                .get(&param.name)
                .filter(|v| !v.is_null())
                .or(param.default.as_ref());
            let Some(value) = value else {
                if param.required {
                    return Err(self.invalid_args(format!("missing argument '{}'", param.name)));
                }
                continue;
            };
            if !param.allowed_values.is_empty() && !param.allowed_values.contains(value) {
                return Err(self.invalid_args(format!(
                    "argument '{}' must be one of {}",
                    param.name,
                    Value::Array(param.allowed_values.clone())
                )));
            }
            match location_of(param, &path, &self.method) {
                HttpParamLocation::Path => {
                    path_values.insert(&param.name, plain_text(value));
                }
                HttpParamLocation::Query => match value {
                    Value::Array(items) => {
                        query.extend(items.iter().map(|v| (param.name.as_str(), plain_text(v))));
                    }
                    other => query.push((&param.name, plain_text(other))),
                },
                HttpParamLocation::Body => {
                    body.insert(param.name.clone(), value.clone());
                }
            }
        }

        let mut url = self.origin.clone();
        if !self.path_segments.is_empty() {
            let mut segments = url
                .path_segments_mut()
                .map_err(|()| self.invalid_args("url cannot have a path"))?;
            segments.clear();
            for template in &self.path_segments {
                let segment = fill(template, |name| path_values.get(name).map(String::as_str));
                // `push` encodes '/' but drops dot segments, which would shift the path.
                if segment != *template && matches!(segment.trim(), "" | "." | "..") {
                    return Err(self.invalid_args("a path argument is empty or not allowed"));
                }
                segments.push(&segment);
            }
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let body = (!body.is_empty()).then_some(Value::Object(body));
        Ok((url, body))
    }
}

#[async_trait]
impl Tool for HttpApiTool {
    fn definition(&self) -> ToolDefinition {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for param in &self.spec.parameters {
            let mut schema = Map::new();
            schema.insert("type".to_string(), json!(param.param_type));
            if param.param_type == "array" {
                schema.insert("items".to_string(), json!({}));
            }
            if !param.description.is_empty() {
                schema.insert("description".to_string(), json!(param.description));
            }
            if !param.allowed_values.is_empty() {
                schema.insert("enum".to_string(), json!(param.allowed_values));
            }
            if let Some(default) = &param.default {
                schema.insert("default".to_string(), default.clone());
            }
            properties.insert(param.name.clone(), Value::Object(schema));
            if param.required {
                required.push(param.name.clone());
            }
        }
        ToolDefinition {
            name: self.spec.name.clone(),
            description: self.spec.description.clone(),
            parameters_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
            capabilities: self.spec.capabilities.clone().unwrap_or_else(|| {
                if self.method == Method::GET {
                    vec![ToolCapability::Network]
                } else {
                    vec![ToolCapability::Network, ToolCapability::ExternalWrite]
                }
            }),
            default_taint: TaintLevel::Untrusted,
        }
    }

    async fn execute(&self, ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        if ctx.cancel.is_cancelled() {
            return Err(RagoError::Cancelled);
        }
        let empty = Map::new();
        let args = match &args {
            Value::Object(map) => map,
            Value::Null => &empty,
            _ => return Err(self.invalid_args("arguments must be a JSON object")),
        };
        let (url, body) = self.url_and_body(args)?;

        let failed = |reason: String| RagoError::ToolExecution {
            tool: self.spec.name.clone(),
            reason,
        };
        let mut req = self.client.request(self.method.clone(), url);
        for (name, template) in &self.headers {
            let Some(value) = fill_context(template, ctx) else {
                continue;
            };
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| failed(format!("header '{name}' has an invalid value")))?;
            value.set_sensitive(true);
            req = req.header(name, value);
        }
        if let Some(body) = body {
            req = req.json(&body);
        }

        let call = async {
            let resp = req.send().await?;
            let status = resp.status();
            let (bytes, truncated) = read_capped(resp, self.spec.max_response_bytes.max(1)).await?;
            Ok::<_, reqwest::Error>((status, bytes, truncated))
        };
        let (status, bytes, truncated) = tokio::select! {
            () = ctx.cancel.cancelled() => return Err(RagoError::Cancelled),
            // The URL may hold personal data, so it stays out of the error.
            res = call => res.map_err(|e| failed(format!("request failed: {}", e.without_url())))?,
        };

        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if status.is_success()
            && let Some(pointer) = &self.spec.response_pointer
        {
            if truncated {
                return Err(failed(
                    "response is larger than max_response_bytes, so response_pointer cannot be applied"
                        .to_string(),
                ));
            }
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|_| failed("response is not valid JSON".to_string()))?;
            text = parsed.pointer(pointer).map_or_else(
                || "null".to_string(),
                |v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                },
            );
        }
        if truncated {
            text.push_str("\n[response truncated]");
        }
        if text.is_empty() {
            text = format!("HTTP {}", status.as_u16());
        } else if !status.is_success() {
            text = format!("HTTP {}: {text}", status.as_u16());
        }
        let mut output = ToolOutput::untrusted(text);
        output.is_error = !status.is_success();
        Ok(output)
    }
}

/// Reads at most `max_bytes` of a response body without buffering the rest.
pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = max_bytes - out.len();
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            return Ok((out, true));
        }
        out.extend_from_slice(&chunk);
    }
    Ok((out, false))
}

fn location_of(param: &HttpParamSpec, path: &str, method: &Method) -> HttpParamLocation {
    param.location.unwrap_or_else(|| {
        if path.contains(&format!("{{{}}}", param.name)) {
            HttpParamLocation::Path
        } else if matches!(*method, Method::GET | Method::DELETE) {
            HttpParamLocation::Query
        } else {
            HttpParamLocation::Body
        }
    })
}

fn placeholders(path: &str) -> impl Iterator<Item = &str> {
    path.split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
}

fn plain_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Replaces every `${NAME}` with the environment variable of that name.
pub(crate) fn expand_env(value: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| "'${' without a closing '}'".to_string())?;
        let name = &after[..end];
        out.push_str(
            &std::env::var(name)
                .map_err(|_| format!("environment variable '{name}' is not set"))?,
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Fills in who the call is made for. Returns `None` when the value needs a subject and the run has
/// none.
fn fill_context(template: &str, ctx: &RunContext) -> Option<String> {
    let subject_id = ctx.principal.as_ref().map(|p| p.subject_id.as_str());
    if template.contains("{subject_id}") && subject_id.is_none() {
        return None;
    }
    Some(fill(template, |name| match name {
        "subject_id" => subject_id,
        "tenant_id" => Some(&ctx.tenant_id),
        "session_id" => Some(&ctx.session_id),
        "run_id" => Some(&ctx.run_id),
        _ => None,
    }))
}

/// Replaces each `{name}` that `lookup` knows, in one pass, so that a value is never expanded again.
fn fill<'a>(template: &str, lookup: impl Fn(&str) -> Option<&'a str>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let known = rest
            .find('}')
            .and_then(|end| lookup(&rest[1..end]).map(|value| (end, value)));
        if let Some((end, value)) = known {
            out.push_str(value);
            rest = &rest[end + 1..];
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}
