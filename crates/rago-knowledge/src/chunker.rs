use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

static SECTION_HEADING_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^(?:#{1,6}\s+.+|(?:Chương|CHƯƠNG|Điều|ĐIỀU)\s+[0-9IVXLCDM]+[\.:]?\s*.*)$").ok()
});

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl Document {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            content: content.into(),
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_meta(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentChunk {
    pub chunk_id: String,
    pub doc_id: String,
    pub chunk_index: usize,
    pub section: Option<String>,
    pub text: String,
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Structure-aware document chunker supporting Markdown headings (`#`..`######`)
/// and Vietnamese legal/administrative headings (`Chương`, `Điều`) with UTF-8 safe overlap.
#[derive(Debug, Clone, Copy)]
pub struct StructuralChunker {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

impl Default for StructuralChunker {
    fn default() -> Self {
        Self {
            max_chars: 1200,
            overlap_chars: 150,
        }
    }
}

impl StructuralChunker {
    pub fn new(max_chars: usize, overlap_chars: usize) -> Self {
        let max_chars = max_chars.max(64);
        let overlap_chars = overlap_chars.min(max_chars / 2);
        Self {
            max_chars,
            overlap_chars,
        }
    }

    pub fn chunk(&self, doc: &Document) -> Vec<DocumentChunk> {
        let sections = split_by_structure(&doc.content);
        let mut chunks = Vec::new();
        let mut chunk_index = 0usize;

        for (heading, body) in sections {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                continue;
            }
            let pieces = split_utf8_with_overlap(trimmed, self.max_chars, self.overlap_chars);
            for piece in pieces {
                let mut meta = doc.metadata.clone();
                meta.insert("doc_id".to_string(), serde_json::json!(doc.id));
                meta.insert("doc_title".to_string(), serde_json::json!(doc.title));
                if let Some(ref h) = heading {
                    meta.insert("section".to_string(), serde_json::json!(h));
                }
                chunks.push(DocumentChunk {
                    chunk_id: format!("{}#chunk_{}", doc.id, chunk_index),
                    doc_id: doc.id.clone(),
                    chunk_index,
                    section: heading.clone(),
                    text: piece,
                    metadata: meta,
                });
                chunk_index += 1;
            }
        }

        chunks
    }
}

fn split_by_structure(text: &str) -> Vec<(Option<String>, String)> {
    let Some(re) = SECTION_HEADING_RE.as_ref() else {
        return vec![(None, text.to_string())];
    };
    let matches: Vec<_> = re.find_iter(text).collect();
    if matches.is_empty() {
        return vec![(None, text.to_string())];
    }

    let mut sections = Vec::new();
    if matches[0].start() > 0 {
        let preamble = text[..matches[0].start()].trim();
        if !preamble.is_empty() {
            sections.push((None, preamble.to_string()));
        }
    }

    for (i, m) in matches.iter().enumerate() {
        let heading = m.as_str().trim().to_string();
        let end = matches.get(i + 1).map_or(text.len(), |next| next.start());
        let body = text[m.start()..end].trim().to_string();
        sections.push((Some(heading), body));
    }

    sections
}

fn split_utf8_with_overlap(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_string()];
    }

    let mut out = Vec::new();
    let step = max_chars.saturating_sub(overlap_chars).max(1);
    let mut start = 0usize;
    while start < chars.len() {
        let end = (start + max_chars).min(chars.len());
        let piece: String = chars[start..end].iter().collect();
        out.push(piece.trim().to_string());
        if end == chars.len() {
            break;
        }
        start += step;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_vietnamese_legal_document_by_dieu_headings() {
        let doc = Document::new(
            "law-134",
            "Luật Trí tuệ nhân tạo 134/2025/QH15",
            "Chương I: Quy định chung\nPhạm vi điều chỉnh của Luật.\n\nĐiều 1. Phân loại rủi ro AI\nHệ thống AI được phân thành 3 mức: Thấp, Trung bình, Cao.\n\nĐiều 2. Báo cáo sự cố 72 giờ\nSự cố nghiêm trọng phải được báo cáo trong vòng 72 giờ.",
        );
        let chunker = StructuralChunker::new(500, 50);
        let chunks = chunker.chunk(&doc);
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks[1].section.as_deref(),
            Some("Điều 1. Phân loại rủi ro AI")
        );
        assert!(chunks[2].text.contains("72 giờ"));
    }

    #[test]
    fn overlap_chunking_handles_multibyte_vietnamese_utf8_cleanly() {
        let text = "Nghị định hướng dẫn bảo vệ dữ liệu cá nhân tiếng Việt 🚀 ".repeat(10);
        let doc = Document::new("doc-utf8", "UTF8 Test", text);
        let chunker = StructuralChunker::new(80, 20);
        let chunks = chunker.chunk(&doc);
        assert!(chunks.len() > 2);
        for c in &chunks {
            assert!(!c.text.is_empty());
        }
    }
}
