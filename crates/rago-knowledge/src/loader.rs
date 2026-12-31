use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use rago_core::RagoError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chunker::Document;
use crate::toc::strip_html_tags;

/// Raw file payload supplied to a `DocumentLoader`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawDocument {
    pub id: String,
    pub filename: String,
    pub mime_type: Option<String>,
    pub bytes: Vec<u8>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

impl RawDocument {
    pub fn from_text(
        id: impl Into<String>,
        filename: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            filename: filename.into(),
            mime_type: Some("text/plain".to_string()),
            bytes: text.into().into_bytes(),
            metadata: BTreeMap::new(),
        }
    }

    pub fn extension(&self) -> Option<String> {
        self.filename
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
    }
}

/// Pluggable document parser trait allowing external projects to plug PDF, DOCX,
/// XLSX, or OCR adapters (`OcrLoaderBridge`) alongside zero-bloat built-in loaders.
#[async_trait]
pub trait DocumentLoader: Send + Sync {
    fn supported_extensions(&self) -> &[&str];
    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError>;
}

/// Built-in Markdown loader (`.md`, `.markdown`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MarkdownLoader;

#[async_trait]
impl DocumentLoader for MarkdownLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["md", "markdown"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let content = String::from_utf8(raw.bytes.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid UTF-8 markdown: {e}")))?;
        let title = content
            .lines()
            .find_map(|l| l.trim().strip_prefix("# ").map(|t| t.trim().to_string()))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| raw.filename.clone());
        let mut doc = Document::new(&raw.id, title, content);
        doc.metadata = raw.metadata.clone();
        doc.metadata
            .entry("source_format".to_string())
            .or_insert_with(|| Value::String("markdown".to_string()));
        Ok(doc)
    }
}

/// Built-in plain text loader (`.txt`, `.log`).
#[derive(Debug, Default, Clone, Copy)]
pub struct PlainTextLoader;

#[async_trait]
impl DocumentLoader for PlainTextLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["txt", "log"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let content = String::from_utf8(raw.bytes.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid UTF-8 text: {e}")))?;
        let title = content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.chars().take(120).collect::<String>())
            .unwrap_or_else(|| raw.filename.clone());
        let mut doc = Document::new(&raw.id, title, content);
        doc.metadata = raw.metadata.clone();
        doc.metadata
            .entry("source_format".to_string())
            .or_insert_with(|| Value::String("text".to_string()));
        Ok(doc)
    }
}

static HTML_TITLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").ok());
static HTML_HEADING_MD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<h([1-6])\b[^>]*>(.*?)</h[1-6]>").ok());
static HTML_SCRIPT_STYLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<(script|style)\b[^>]*>.*?</(script|style)>").ok());
static HTML_BLOCK_END_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)</(?:p|div|li|tr|section|article|br)\s*/?>").ok());

/// Built-in pure-Rust HTML loader converting `<h1>..<h6>` into Markdown headings
/// while removing `<script>`/`<style>` blocks cleanly.
#[derive(Debug, Default, Clone, Copy)]
pub struct HtmlLoader;

#[async_trait]
impl DocumentLoader for HtmlLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["html", "htm"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let html = String::from_utf8(raw.bytes.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid UTF-8 html: {e}")))?;

        let title = HTML_TITLE_RE
            .as_ref()
            .and_then(|re| re.captures(&html))
            .and_then(|c| c.get(1))
            .map(|m| strip_html_tags(m.as_str()).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.filename.clone());

        let cleaned = match HTML_SCRIPT_STYLE_RE.as_ref() {
            Some(re) => re.replace_all(&html, "\n").to_string(),
            None => html,
        };

        let with_md_headings = match HTML_HEADING_MD_RE.as_ref() {
            Some(re) => re
                .replace_all(&cleaned, |caps: &regex::Captures<'_>| {
                    let lvl = caps
                        .get(1)
                        .and_then(|m| m.as_str().parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 6);
                    let inner = caps
                        .get(2)
                        .map(|m| strip_html_tags(m.as_str()))
                        .unwrap_or_default();
                    format!("\n{} {}\n", "#".repeat(lvl), inner.trim())
                })
                .to_string(),
            None => cleaned,
        };

        let with_breaks = match HTML_BLOCK_END_RE.as_ref() {
            Some(re) => re.replace_all(&with_md_headings, "\n").to_string(),
            None => with_md_headings,
        };

        let plain = strip_html_tags(&with_breaks);
        let normalized = plain
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");

        let mut doc = Document::new(&raw.id, title, normalized);
        doc.metadata = raw.metadata.clone();
        doc.metadata
            .entry("source_format".to_string())
            .or_insert_with(|| Value::String("html".to_string()));
        Ok(doc)
    }
}

/// Built-in pure-Rust JSON/CSV loader rendering tabular rows as compact Markdown tables
/// so atomic table chunking and BM25/Vector search preserve column semantics.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonCsvLoader;

#[async_trait]
impl DocumentLoader for JsonCsvLoader {
    fn supported_extensions(&self) -> &[&str] {
        &["json", "csv"]
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let text = String::from_utf8(raw.bytes.clone())
            .map_err(|e| RagoError::InvalidSpec(format!("invalid UTF-8 data: {e}")))?;
        let ext = raw.extension().unwrap_or_default();
        let rendered = if ext == "csv" {
            csv_to_markdown_table(&text)
        } else {
            json_to_markdown(&text)?
        };
        let mut doc = Document::new(&raw.id, &raw.filename, rendered);
        doc.metadata = raw.metadata.clone();
        doc.metadata
            .entry("source_format".to_string())
            .or_insert_with(|| {
                Value::String(if ext == "csv" { "csv" } else { "json" }.to_string())
            });
        Ok(doc)
    }
}

fn csv_to_markdown_table(csv: &str) -> String {
    let rows: Vec<Vec<String>> = csv
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(parse_csv_line)
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let header = &rows[0];
    let mut out = String::new();
    out.push_str("| ");
    out.push_str(&header.join(" | "));
    out.push_str(" |\n| ");
    out.push_str(&header.iter().map(|_| "---").collect::<Vec<_>>().join(" | "));
    out.push_str(" |\n");
    for row in rows.iter().skip(1) {
        let mut padded = row.clone();
        while padded.len() < header.len() {
            padded.push(String::new());
        }
        padded.truncate(header.len());
        out.push_str("| ");
        out.push_str(&padded.join(" | "));
        out.push_str(" |\n");
    }
    out
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    current.push('"');
                    let _ = chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                cells.push(current.trim().replace('|', "\\|"));
                current.clear();
            }
            _ => current.push(c),
        }
    }
    cells.push(current.trim().replace('|', "\\|"));
    cells
}

fn json_to_markdown(raw_json: &str) -> Result<String, RagoError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| RagoError::InvalidSpec(format!("invalid JSON document: {e}")))?;
    if let Value::Array(arr) = &val
        && let Some(Value::Object(first)) = arr.first()
    {
        let headers: Vec<String> = first.keys().cloned().collect();
        if !headers.is_empty() {
            let mut out = String::new();
            out.push_str("| ");
            out.push_str(&headers.join(" | "));
            out.push_str(" |\n| ");
            out.push_str(
                &headers
                    .iter()
                    .map(|_| "---")
                    .collect::<Vec<_>>()
                    .join(" | "),
            );
            out.push_str(" |\n");
            for item in arr {
                if let Value::Object(obj) = item {
                    let row: Vec<String> = headers
                        .iter()
                        .map(|h| {
                            obj.get(h)
                                .map(compact_json_cell)
                                .unwrap_or_default()
                                .replace('|', "\\|")
                        })
                        .collect();
                    out.push_str("| ");
                    out.push_str(&row.join(" | "));
                    out.push_str(" |\n");
                }
            }
            return Ok(out);
        }
    }
    serde_json::to_string_pretty(&val).map_err(RagoError::from)
}

fn compact_json_cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Callback-based bridge allowing callers to plug external OCR/PDF/DOCX services
/// (e.g. `rago-gov-vn::HttpVnOcrAdapter`, `pdf-extract`, `lopdf`) without bloating core dependencies.
#[async_trait]
pub trait ExternalTextExtractor: Send + Sync {
    async fn extract_text(&self, raw: &RawDocument) -> Result<String, RagoError>;
}

pub struct OcrLoaderBridge {
    extensions: Vec<&'static str>,
    extractor: Arc<dyn ExternalTextExtractor>,
}

impl OcrLoaderBridge {
    pub fn new(extensions: Vec<&'static str>, extractor: Arc<dyn ExternalTextExtractor>) -> Self {
        Self {
            extensions,
            extractor,
        }
    }
}

#[async_trait]
impl DocumentLoader for OcrLoaderBridge {
    fn supported_extensions(&self) -> &[&str] {
        &self.extensions
    }

    async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let text = self.extractor.extract_text(raw).await?;
        let mut doc = Document::new(&raw.id, &raw.filename, text);
        doc.metadata = raw.metadata.clone();
        doc.metadata
            .entry("source_format".to_string())
            .or_insert_with(|| Value::String("ocr".to_string()));
        Ok(doc)
    }
}

/// Registry routing `RawDocument` files to the matching `DocumentLoader` by file extension.
#[derive(Clone, Default)]
pub struct LoaderRegistry {
    loaders: Vec<Arc<dyn DocumentLoader>>,
}

impl LoaderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-populated with all pure-Rust built-in loaders
    /// (`Markdown`, `PlainText`, `Html`, `JsonCsv`, and Word and Excel with the `office` feature).
    pub fn with_defaults() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(MarkdownLoader));
        reg.register(Arc::new(PlainTextLoader));
        reg.register(Arc::new(HtmlLoader));
        reg.register(Arc::new(JsonCsvLoader));
        #[cfg(feature = "office")]
        {
            reg.register(Arc::new(crate::office::DocxLoader));
            reg.register(Arc::new(crate::office::SpreadsheetLoader));
        }
        reg
    }

    pub fn register(&mut self, loader: Arc<dyn DocumentLoader>) {
        self.loaders.push(loader);
    }

    pub async fn load(&self, raw: &RawDocument) -> Result<Document, RagoError> {
        let ext = raw.extension().unwrap_or_else(|| "txt".to_string());
        for loader in self.loaders.iter().rev() {
            if loader
                .supported_extensions()
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&ext))
            {
                return loader.load(raw).await;
            }
        }
        Err(RagoError::InvalidSpec(format!(
            "no DocumentLoader registered for extension '.{ext}'"
        )))
    }
}
