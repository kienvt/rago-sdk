use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Whether an AG-UI 1.0 interrupt was answered or abandoned (`ResumeEntry.status`, #116).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgUiResumeStatus {
    Resolved,
    Cancelled,
}

/// One AG-UI 1.0 `ResumeEntry` answering a HITL interrupt (`RunAgentInput.resume[]`, #94, #116).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiResume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgUiResumeStatus>,
    #[serde(default)]
    pub payload: Value,
}

/// Accepts the AG-UI 1.0 `ResumeEntry[]` form and the single-object form used by rago v0.4.0.
fn deserialize_resume<'de, D>(deserializer: D) -> Result<Option<Vec<AgUiResume>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<AgUiResume>),
        One(AgUiResume),
    }
    Ok(
        Option::<OneOrMany>::deserialize(deserializer)?.map(|value| match value {
            OneOrMany::Many(entries) => entries,
            OneOrMany::One(entry) => vec![entry],
        }),
    )
}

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
    /// AG-UI 1.0 answers to the interrupts of the previous run (#94, #116).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_resume"
    )]
    pub resume: Option<Vec<AgUiResume>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgUiRole {
    Developer,
    System,
    Assistant,
    User,
    Tool,
    /// AG-UI 1.0 reasoning transcript role (#97 — preserved on wire, skipped when calling LLMs).
    Reasoning,
    /// AG-UI 1.0 activity transcript role (#97 — preserved on wire, skipped when calling LLMs).
    Activity,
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

/// AG-UI 1.0 structured media source (`data` base64 or `url`, #98).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgUiMediaSource {
    Data {
        value: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Url {
        value: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

impl AgUiMediaSource {
    fn as_parts(&self, default_mime: &str) -> (Option<String>, Option<String>, String) {
        match self {
            Self::Data { value, mime_type } => (None, Some(value.clone()), mime_type.clone()),
            Self::Url { value, mime_type } => (
                Some(value.clone()),
                None,
                mime_type
                    .clone()
                    .unwrap_or_else(|| default_mime.to_string()),
            ),
        }
    }
}

/// Multimodal input content block per AG-UI 1.0 spec (text, structured media `image`/`audio`/`video`/`document`, and legacy `binary`, #98).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgUiInputContent {
    Text {
        text: String,
    },
    Image {
        source: AgUiMediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Audio {
        source: AgUiMediaSource,
    },
    Video {
        source: AgUiMediaSource,
    },
    Document {
        source: AgUiMediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Binary {
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
}

/// Polymorphic AG-UI message content accepting either a plain string or an array of multimodal parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgUiMessageContent {
    Text(String),
    Parts(Vec<AgUiInputContent>),
    /// Open JSON payload of an `activity` message (#97). Never forwarded to the model.
    Activity(Map<String, Value>),
}

impl AgUiMessageContent {
    /// Extracts concatenated plain text content (ignoring binary/media attachments).
    pub fn text_only(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Activity(_) => String::new(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    AgUiInputContent::Text { text } => Some(text.as_str()),
                    AgUiInputContent::Image { .. }
                    | AgUiInputContent::Audio { .. }
                    | AgUiInputContent::Video { .. }
                    | AgUiInputContent::Document { .. }
                    | AgUiInputContent::Binary { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// Converts AG-UI text & multimodal parts into `rago_core::ContentPart` items.
    pub fn to_content_parts(&self) -> Vec<rago_core::ContentPart> {
        match self {
            Self::Text(s) => {
                if s.is_empty() {
                    Vec::new()
                } else {
                    vec![rago_core::ContentPart::Text { text: s.clone() }]
                }
            }
            Self::Activity(_) => Vec::new(),
            Self::Parts(parts) => parts
                .iter()
                .map(|p| match p {
                    AgUiInputContent::Text { text } => {
                        rago_core::ContentPart::Text { text: text.clone() }
                    }
                    AgUiInputContent::Image { source, .. } => {
                        let (url, base64, mime_type) = source.as_parts("image/png");
                        rago_core::ContentPart::Image {
                            url,
                            base64,
                            mime_type,
                        }
                    }
                    AgUiInputContent::Audio { source } => {
                        let (url, base64, mime_type) = source.as_parts("audio/mpeg");
                        rago_core::ContentPart::File {
                            filename: "audio.bin".to_string(),
                            mime_type,
                            base64,
                            url,
                        }
                    }
                    AgUiInputContent::Video { source } => {
                        let (url, base64, mime_type) = source.as_parts("video/mp4");
                        rago_core::ContentPart::File {
                            filename: "video.mp4".to_string(),
                            mime_type,
                            base64,
                            url,
                        }
                    }
                    AgUiInputContent::Document { source, filename } => {
                        let (url, base64, mime_type) = source.as_parts("application/pdf");
                        rago_core::ContentPart::File {
                            filename: filename
                                .clone()
                                .unwrap_or_else(|| "document.pdf".to_string()),
                            mime_type,
                            base64,
                            url,
                        }
                    }
                    AgUiInputContent::Binary {
                        mime_type,
                        url,
                        data,
                        filename,
                        ..
                    } => {
                        if mime_type.starts_with("image/") {
                            rago_core::ContentPart::Image {
                                url: url.clone(),
                                base64: data.clone(),
                                mime_type: mime_type.clone(),
                            }
                        } else {
                            rago_core::ContentPart::File {
                                filename: filename
                                    .clone()
                                    .unwrap_or_else(|| "attachment.bin".to_string()),
                                mime_type: mime_type.clone(),
                                base64: data.clone(),
                                url: url.clone(),
                            }
                        }
                    }
                })
                .collect(),
        }
    }
}

impl From<String> for AgUiMessageContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for AgUiMessageContent {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgUiMessage {
    pub id: String,
    pub role: AgUiRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<AgUiMessageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<AgUiToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Producer-defined kind of an `activity` message (#97).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_type: Option<String>,
}

impl AgUiMessage {
    pub fn user(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::User,
            content: Some(AgUiMessageContent::Text(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            activity_type: None,
        }
    }

    pub fn user_parts(id: impl Into<String>, parts: Vec<AgUiInputContent>) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::User,
            content: Some(AgUiMessageContent::Parts(parts)),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            activity_type: None,
        }
    }

    pub fn assistant(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::Assistant,
            content: Some(AgUiMessageContent::Text(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            activity_type: None,
        }
    }

    pub fn tool(
        id: impl Into<String>,
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            role: AgUiRole::Tool,
            content: Some(AgUiMessageContent::Text(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            activity_type: None,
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
