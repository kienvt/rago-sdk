use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Hierarchical Table-of-Contents node extracted directly from document structure (0 LLM tokens).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocNode {
    pub node_id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    pub level: u8,
    pub title: String,
    /// Full breadcrumb path, e.g. `"Luật AI 134 > Chương II > Điều 18"`.
    pub heading_path: String,
    /// Normalized canonical section key, e.g. `"dieu-18"`, `"chuong-ii"`, `"1.2.1"`.
    #[serde(default)]
    pub canonical_ref: Option<String>,
    #[serde(default)]
    pub page_range: Option<(u32, u32)>,
    /// UTF-8 character-boundary byte offsets `(start, end)` within the document content.
    pub byte_range: (usize, usize),
    #[serde(default)]
    pub children: Vec<TocNode>,
}

/// Complete hierarchical outline of a document used for TOC-aware chunking,
/// PageIndex-style tree navigation, and zero-LLM Graph KB linking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentOutline {
    pub doc_id: String,
    pub doc_title: String,
    /// Canonical document identifier if recognized (e.g. `"134/2025/QH15"`, `"142/2026/NĐ-CP"`).
    #[serde(default)]
    pub canonical_code: Option<String>,
    #[serde(default)]
    pub roots: Vec<TocNode>,
}

impl DocumentOutline {
    /// Returns a flattened pre-order list of references to every node in the outline.
    pub fn flatten_nodes(&self) -> Vec<&TocNode> {
        let mut out = Vec::new();
        for root in &self.roots {
            collect_nodes(root, &mut out);
        }
        out
    }

    /// Finds a node by exact `node_id` or `canonical_ref` (case-insensitive).
    pub fn find_node(&self, id_or_ref: &str) -> Option<&TocNode> {
        let needle = id_or_ref.trim().to_lowercase();
        self.flatten_nodes().into_iter().find(|n| {
            n.node_id.eq_ignore_ascii_case(&needle)
                || n.canonical_ref
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(&needle))
        })
    }

    /// Renders a compact, token-efficient indented Table of Contents for PageIndex-style
    /// Agent tree navigation (`get_document_toc`).
    pub fn render_compact_toc(&self) -> String {
        let mut buf = String::new();
        buf.push_str(&format!(
            "Document: {} (id={})",
            self.doc_title, self.doc_id
        ));
        if let Some(ref code) = self.canonical_code {
            buf.push_str(&format!(" [{}]", code));
        }
        buf.push('\n');
        if self.roots.is_empty() {
            buf.push_str("  (no structured headings detected)\n");
            return buf;
        }
        for root in &self.roots {
            render_node_recursive(root, 0, &mut buf);
        }
        buf
    }

    /// Extracts the exact section slice for a given `TocNode` safely along UTF-8 boundaries.
    pub fn slice_section_text<'a>(&self, content: &'a str, node: &TocNode) -> &'a str {
        let start = floor_char_boundary(content, node.byte_range.0.min(content.len()));
        let end = floor_char_boundary(content, node.byte_range.1.min(content.len()));
        if start <= end {
            content[start..end].trim()
        } else {
            ""
        }
    }
}

fn collect_nodes<'a>(node: &'a TocNode, out: &mut Vec<&'a TocNode>) {
    out.push(node);
    for child in &node.children {
        collect_nodes(child, out);
    }
}

fn render_node_recursive(node: &TocNode, depth: usize, buf: &mut String) {
    let indent = "  ".repeat(depth);
    buf.push_str(&format!("{}- [{}] {}", indent, node.node_id, node.title));
    if let Some((p1, p2)) = node.page_range {
        if p1 == p2 {
            buf.push_str(&format!(" (p.{p1})"));
        } else {
            buf.push_str(&format!(" (p.{p1}-{p2})"));
        }
    }
    buf.push('\n');
    for child in &node.children {
        render_node_recursive(child, depth + 1, buf);
    }
}

/// Pluggable Table-of-Contents extractor trait (0 LLM tokens required).
pub trait TocExtractor: Send + Sync {
    fn name(&self) -> &str;
    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline;
}

#[derive(Debug, Clone)]
struct RawHeading {
    level: u8,
    title: String,
    canonical_ref: Option<String>,
    start_byte: usize,
}

static DOC_CODE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b([0-9]{1,4}/[0-9]{4}/(?:QH[0-9]{1,2}|NĐ-CP|ND-CP|TT-[A-ZĐ0-9-]+|QĐ-[A-ZĐ0-9-]+|QD-[A-ZĐ0-9-]+|NQ-[A-ZĐ0-9-]+|VBHN-[A-ZĐ0-9-]+|CT-[A-ZĐ0-9-]+|CV-[A-ZĐ0-9-]+))\b",
    )
    .ok()
});

static MD_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^(#{1,6})\s+(.+?)\s*$").ok());

static VN_LEGAL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?mi)^[ \t]*(Phần\s+(?:thứ\s+)?[0-9IVXLCDM]+[^\r\n]*|Chương\s+[0-9IVXLCDM]+[^\r\n]*|Mục\s+[0-9IVXLCDM]+[^\r\n]*|Điều\s+[0-9]+[a-z]?[\.:\s][^\r\n]*|Khoản\s+[0-9]+[\.:\s][^\r\n]*|Phụ\s+lục\s+[0-9IVXLCDM]+[^\r\n]*)$",
    )
    .ok()
});

static NUMBERED_HEADING_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*([0-9]+(?:\.[0-9]+){0,4})[\.\)]\s+([^\r\n]{2,140})$").ok()
});

static HTML_HEADING_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<h([1-6])\b[^>]*>(.*?)</h[1-6]>").ok());

static HTML_TAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").ok());

/// Extracts a canonical Vietnamese legal/administrative document code such as
/// `"134/2025/QH15"`, `"142/2026/NĐ-CP"`, or `"05/2026/TT-BCA"` from title or content.
pub fn extract_canonical_doc_code(text: &str) -> Option<String> {
    let re = DOC_CODE_RE.as_ref()?;
    re.captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_uppercase())
}

/// Extracts Markdown ATX headings (`#` through `######`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MarkdownTocExtractor;

impl TocExtractor for MarkdownTocExtractor {
    fn name(&self) -> &str {
        "markdown"
    }

    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline {
        let mut headings = Vec::new();
        if let Some(re) = MD_HEADING_RE.as_ref() {
            let mut in_fence = false;
            let mut offset = 0usize;
            for line in content.split_inclusive('\n') {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    in_fence = !in_fence;
                } else if !in_fence {
                    let clean_line = line.trim_end_matches(['\r', '\n']);
                    if let Some(caps) = re.captures(clean_line)
                        && let (Some(hashes), Some(title)) = (caps.get(1), caps.get(2))
                    {
                        let title_str = title.as_str().trim_end_matches('#').trim().to_string();
                        headings.push(RawHeading {
                            level: hashes.as_str().len().min(6) as u8,
                            canonical_ref: Some(slugify_ref(&title_str)),
                            title: title_str,
                            start_byte: offset,
                        });
                    }
                }
                offset += line.len();
            }
        }
        build_outline(doc_id, doc_title, content, headings)
    }
}

/// Extracts Vietnamese legal & administrative hierarchy:
/// `Phần` (1) → `Chương` / `Phụ lục` (2) → `Mục` (3) → `Điều` (4) → `Khoản` (5).
#[derive(Debug, Default, Clone, Copy)]
pub struct VnLegalTocExtractor;

impl TocExtractor for VnLegalTocExtractor {
    fn name(&self) -> &str {
        "vn_legal"
    }

    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline {
        let mut headings = Vec::new();
        if let Some(re) = VN_LEGAL_RE.as_ref() {
            for m in re.find_iter(content) {
                let raw = m.as_str().trim();
                let lower = raw.to_lowercase();
                let (level, canonical_ref) = if lower.starts_with("phần ") {
                    (1u8, extract_vn_ref("phan", raw))
                } else if lower.starts_with("chương ") {
                    (2u8, extract_vn_ref("chuong", raw))
                } else if lower.starts_with("phụ lục ") {
                    (2u8, extract_vn_ref("phu-luc", raw))
                } else if lower.starts_with("mục ") {
                    (3u8, extract_vn_ref("muc", raw))
                } else if lower.starts_with("điều ") {
                    (4u8, extract_vn_ref("dieu", raw))
                } else if lower.starts_with("khoản ") {
                    (5u8, extract_vn_ref("khoan", raw))
                } else {
                    continue;
                };
                headings.push(RawHeading {
                    level,
                    title: raw.to_string(),
                    canonical_ref,
                    start_byte: m.start(),
                });
            }
        }
        build_outline(doc_id, doc_title, content, headings)
    }
}

/// Extracts hierarchical numbered outlines (`1.`, `1.1.`, `1.1.1.`, `2.3.1.2.`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NumberedOutlineExtractor;

impl TocExtractor for NumberedOutlineExtractor {
    fn name(&self) -> &str {
        "numbered_outline"
    }

    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline {
        let mut headings = Vec::new();
        if let Some(re) = NUMBERED_HEADING_RE.as_ref() {
            for caps in re.captures_iter(content) {
                if let (Some(full), Some(num), Some(title)) =
                    (caps.get(0), caps.get(1), caps.get(2))
                {
                    let num_str = num.as_str();
                    let level = (num_str.split('.').count()).clamp(1, 6) as u8;
                    let title_clean = format!("{num_str}. {}", title.as_str().trim());
                    headings.push(RawHeading {
                        level,
                        title: title_clean,
                        canonical_ref: Some(format!("sec-{num_str}")),
                        start_byte: full.start(),
                    });
                }
            }
        }
        build_outline(doc_id, doc_title, content, headings)
    }
}

/// Extracts HTML `<h1>`..`<h6>` headings cleanly stripping inner tags.
#[derive(Debug, Default, Clone, Copy)]
pub struct HtmlTocExtractor;

impl TocExtractor for HtmlTocExtractor {
    fn name(&self) -> &str {
        "html"
    }

    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline {
        let mut headings = Vec::new();
        if let Some(re) = HTML_HEADING_RE.as_ref() {
            for caps in re.captures_iter(content) {
                if let (Some(full), Some(lvl), Some(inner)) =
                    (caps.get(0), caps.get(1), caps.get(2))
                {
                    let level = lvl.as_str().parse::<u8>().unwrap_or(1).clamp(1, 6);
                    let plain = strip_html_tags(inner.as_str())
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !plain.is_empty() {
                        headings.push(RawHeading {
                            level,
                            canonical_ref: Some(slugify_ref(&plain)),
                            title: plain,
                            start_byte: full.start(),
                        });
                    }
                }
            }
        }
        build_outline(doc_id, doc_title, content, headings)
    }
}

/// Auto-detecting composite extractor selecting the richest structural outline among
/// HTML, Vietnamese Legal, Markdown, and Numbered Outlines (0 LLM tokens).
#[derive(Debug, Default, Clone, Copy)]
pub struct CompositeTocExtractor;

impl TocExtractor for CompositeTocExtractor {
    fn name(&self) -> &str {
        "composite"
    }

    fn extract(&self, doc_id: &str, doc_title: &str, content: &str) -> DocumentOutline {
        // Priority heuristic: HTML tags -> VN Legal -> Markdown -> Numbered Outline,
        // picking whichever yields the richest structured outline.
        let html = HtmlTocExtractor.extract(doc_id, doc_title, content);
        if !html.roots.is_empty() {
            return html;
        }

        let vn = VnLegalTocExtractor.extract(doc_id, doc_title, content);
        let md = MarkdownTocExtractor.extract(doc_id, doc_title, content);
        let num = NumberedOutlineExtractor.extract(doc_id, doc_title, content);

        let vn_count = vn.flatten_nodes().len();
        let md_count = md.flatten_nodes().len();
        let num_count = num.flatten_nodes().len();

        if vn_count >= md_count && vn_count >= num_count && vn_count > 0 {
            vn
        } else if md_count >= num_count && md_count > 0 {
            md
        } else if num_count > 0 {
            num
        } else {
            build_outline(doc_id, doc_title, content, Vec::new())
        }
    }
}

fn build_outline(
    doc_id: &str,
    doc_title: &str,
    content: &str,
    headings: Vec<RawHeading>,
) -> DocumentOutline {
    let canonical_code =
        extract_canonical_doc_code(doc_title).or_else(|| extract_canonical_doc_code(content));

    if headings.is_empty() {
        return DocumentOutline {
            doc_id: doc_id.to_string(),
            doc_title: doc_title.to_string(),
            canonical_code,
            roots: Vec::new(),
        };
    }

    // Compute byte_range for every heading: extends up to the next heading of level <= current level.
    let mut flat_nodes: Vec<(Option<usize>, TocNode)> = Vec::with_capacity(headings.len());
    let mut stack: Vec<(u8, usize)> = Vec::new(); // (level, index in flat_nodes)

    for (idx, h) in headings.iter().enumerate() {
        while let Some(&(top_level, _)) = stack.last() {
            if top_level >= h.level {
                stack.pop();
            } else {
                break;
            }
        }
        let parent_idx = stack.last().map(|&(_, pi)| pi);
        let parent_id = parent_idx.map(|pi| flat_nodes[pi].1.node_id.clone());

        let end_byte = headings
            .iter()
            .skip(idx + 1)
            .find(|next| next.level <= h.level)
            .map_or(content.len(), |next| next.start_byte);

        let heading_path = match parent_idx {
            Some(pi) => format!("{} > {}", flat_nodes[pi].1.heading_path, h.title),
            None => format!("{doc_title} > {}", h.title),
        };

        let node_id = match &h.canonical_ref {
            Some(r) if !r.is_empty() => format!("{doc_id}::toc::{idx}_{r}"),
            _ => format!("{doc_id}::toc::{idx}"),
        };

        let node = TocNode {
            node_id,
            parent_id,
            level: h.level,
            title: h.title.clone(),
            heading_path,
            canonical_ref: h.canonical_ref.clone(),
            page_range: None,
            byte_range: (h.start_byte, end_byte),
            children: Vec::new(),
        };
        flat_nodes.push((parent_idx, node));
        stack.push((h.level, idx));
    }

    // Assemble tree from bottom up so parent children remain in document order.
    let mut built: Vec<Option<TocNode>> = flat_nodes.into_iter().map(|(_, n)| Some(n)).collect();
    // Re-derive parent indices by matching parent_id.
    let parent_ids: Vec<Option<String>> = built
        .iter()
        .map(|opt| opt.as_ref().and_then(|n| n.parent_id.clone()))
        .collect();
    let node_ids: Vec<String> = built
        .iter()
        .map(|opt| opt.as_ref().map(|n| n.node_id.clone()).unwrap_or_default())
        .collect();

    for idx in (0..built.len()).rev() {
        if let Some(ref pid) = parent_ids[idx]
            && let Some(pidx) = node_ids.iter().position(|id| id == pid)
            && let Some(child) = built[idx].take()
            && let Some(parent) = built[pidx].as_mut()
        {
            parent.children.push(child);
        }
    }

    fn reverse_children(node: &mut TocNode) {
        node.children.reverse();
        for c in &mut node.children {
            reverse_children(c);
        }
    }

    let mut roots: Vec<TocNode> = built.into_iter().flatten().collect();
    for root in &mut roots {
        reverse_children(root);
    }

    DocumentOutline {
        doc_id: doc_id.to_string(),
        doc_title: doc_title.to_string(),
        canonical_code,
        roots,
    }
}

fn extract_vn_ref(prefix: &str, heading: &str) -> Option<String> {
    let tokens: Vec<&str> = heading.split_whitespace().collect();
    // Handle "Phụ lục I" (2 keyword words) vs "Điều 18." (1 keyword word)
    let num_token = if prefix == "phu-luc"
        || (prefix == "phan" && tokens.get(1).is_some_and(|t| t.eq_ignore_ascii_case("thứ")))
    {
        tokens.get(2)
    } else {
        tokens.get(1)
    }?;
    let clean = num_token
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    if clean.is_empty() {
        None
    } else {
        Some(format!("{prefix}-{clean}"))
    }
}

pub(crate) fn slugify_ref(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_end_matches('-').to_string()
}

pub(crate) fn strip_html_tags(input: &str) -> String {
    match HTML_TAG_RE.as_ref() {
        Some(re) => re.replace_all(input, " ").to_string(),
        None => input.to_string(),
    }
}

pub(crate) fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}
