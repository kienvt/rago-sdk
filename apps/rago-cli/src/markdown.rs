use ratatui::text::{Line, Span};

use crate::theme::TuiTheme;

pub fn render_markdown(input: &str, theme: &TuiTheme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code_block = false;

    for raw in input.lines() {
        let trimmed = raw.trim_start();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            let lang = fence_rest.trim();
            if in_code_block {
                let label = if lang.is_empty() {
                    "─── code ───".to_string()
                } else {
                    format!("─── {lang} ───")
                };
                lines.push(Line::from(Span::styled(label, theme.code_fence_label)));
            } else {
                lines.push(Line::from(Span::styled(
                    "───────────".to_string(),
                    theme.code_fence_label,
                )));
            }
            continue;
        }
        if in_code_block {
            lines.push(Line::from(Span::styled(
                format!("  {raw}"),
                theme.code_block,
            )));
            continue;
        }
        if trimmed == "---" || trimmed == "***" {
            lines.push(Line::from(Span::styled(
                "────────────────────────────────────────".to_string(),
                theme.muted,
            )));
            continue;
        }
        if let Some(h) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            lines.push(Line::from(Span::styled(h.to_string(), theme.heading)));
            continue;
        }
        if let Some(q) = trimmed.strip_prefix("> ") {
            lines.push(Line::from(Span::styled(format!("│ {q}"), theme.quote)));
            continue;
        }
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let mut spans = vec![Span::styled("  • ".to_string(), theme.title)];
            spans.extend(parse_inline_spans(item, theme));
            lines.push(Line::from(spans));
            continue;
        }
        lines.push(Line::from(parse_inline_spans(raw, theme)));
    }
    if lines.is_empty() {
        lines.push(Line::from(String::new()));
    }
    lines
}

fn parse_inline_spans(line: &str, theme: &TuiTheme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut buf = String::new();

    while i < len {
        if chars[i] == '`'
            && let Some(end) = (i + 1..len).find(|&idx| chars[idx] == '`')
        {
            if !buf.is_empty() {
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let code: String = chars[i + 1..end].iter().collect();
            spans.push(Span::styled(code, theme.inline_code));
            i = end + 1;
            continue;
        }
        if i + 1 < len
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = (i + 2..len.saturating_sub(1))
                .find(|&idx| chars[idx] == '*' && chars[idx + 1] == '*')
        {
            if !buf.is_empty() {
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let bold_text: String = chars[i + 2..end].iter().collect();
            spans.push(Span::styled(bold_text, theme.bold));
            i = end + 2;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        spans.push(Span::raw(buf));
    }
    if spans.is_empty() {
        spans.push(Span::raw(String::new()));
    }
    spans
}
