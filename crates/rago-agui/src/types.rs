use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Standard AG-UI 1.0 request payload sent by CopilotKit (`@ag-ui/client`) or any AG-UI frontend.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunAgentInput {
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub state: Value,
    #[serde(default)]
    pub messages: Vec<AgUiMessage>,
    #[serde(default)]
    pub tools: Vec<AgUiTool>,
    #[serde(default)]
    pub context: Vec<AgUiContext>,
    #[serde(default)]
    pub forwarded_props: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgUiRole {
    Developer,
    System,
    Assistant,
    User,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiToolFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_function_type")]
    pub kind: String,
    pub function: AgUiToolFunction,
}

fn default_function_type() -> String {
    "function".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiMessage {
    pub id: String,
    pub role: AgUiRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<AgUiToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl AgUiMessage {
    pub fn user(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::User,
            content: Some(content.into()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::Assistant,
            content: Some(content.into()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

/// Frontend-defined tool schema supplied by CopilotKit (`useCopilotAction` / `useFrontendTool`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
}

/// Application context item injected by CopilotKit (`useCopilotReadable`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiContext {
    pub description: String,
    pub value: String,
}

/// RFC 6902 JSON Patch operation used by `AgUiEvent::StateDelta`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum JsonPatchOp {
    Add { path: String, value: Value },
    Remove { path: String },
    Replace { path: String, value: Value },
    Move { from: String, path: String },
    Copy { from: String, path: String },
    Test { path: String, value: Value },
}

/// Computes a minimal RFC 6902 JSON Patch transforming `old` into `new`
/// for efficient `STATE_DELTA` bi-directional shared-state synchronization.
pub fn compute_json_patch(old: &Value, new: &Value) -> Vec<JsonPatchOp> {
    let mut ops = Vec::new();
    diff_values("", old, new, &mut ops);
    ops
}

fn diff_values(prefix: &str, old: &Value, new: &Value, ops: &mut Vec<JsonPatchOp>) {
    if old == new {
        return;
    }
    match (old, new) {
        (Value::Object(old_map), Value::Object(new_map)) => {
            diff_objects(prefix, old_map, new_map, ops);
        }
        _ => {
            ops.push(JsonPatchOp::Replace {
                path: if prefix.is_empty() {
                    "/".to_string()
                } else {
                    prefix.to_string()
                },
                value: new.clone(),
            });
        }
    }
}

fn diff_objects(
    prefix: &str,
    old_map: &Map<String, Value>,
    new_map: &Map<String, Value>,
    ops: &mut Vec<JsonPatchOp>,
) {
    for key in old_map.keys() {
        if !new_map.contains_key(key) {
            ops.push(JsonPatchOp::Remove {
                path: format!("{prefix}/{}", escape_json_pointer(key)),
            });
        }
    }
    for (key, new_val) in new_map {
        let path = format!("{prefix}/{}", escape_json_pointer(key));
        match old_map.get(key) {
            None => ops.push(JsonPatchOp::Add {
                path,
                value: new_val.clone(),
            }),
            Some(old_val) => diff_values(&path, old_val, new_val, ops),
        }
    }
}

fn escape_json_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}
