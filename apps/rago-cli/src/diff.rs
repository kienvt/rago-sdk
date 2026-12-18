use ratatui::text::{Line, Span};

use crate::theme::TuiTheme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedDiff {
    pub file_path: String,
    pub added: usize,
    pub removed: usize,
    pub raw_diff: String,
}

pub fn build_unified_diff(
    file_path: impl Into<String>,
    old_text: &str,
    new_text: &str,
) -> UnifiedDiff {
    let path = file_path.into();
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_lines.len().saturating_sub(suffix);
    let new_mid_end = new_lines.len().saturating_sub(suffix);
    let removed = old_mid_end.saturating_sub(prefix);
    let added = new_mid_end.saturating_sub(prefix);

    let ctx_before_start = prefix.saturating_sub(2);
    let ctx_after_end_old = (old_mid_end + 2).min(old_lines.len());
    let ctx_after_end_new = (new_mid_end + 2).min(new_lines.len());

    let mut out = vec![format!("--- a/{path}"), format!("+++ b/{path}")];
    if removed == 0 && added == 0 {
        out.push("@@ no changes @@".to_string());
    } else {
        out.push(format!(
            "@@ -{},{} +{},{} @@",
            ctx_before_start + 1,
            ctx_after_end_old.saturating_sub(ctx_before_start),
            ctx_before_start + 1,
            ctx_after_end_new.saturating_sub(ctx_before_start)
        ));
        for line in &old_lines[ctx_before_start..prefix] {
            out.push(format!(" {line}"));
        }
        for line in &old_lines[prefix..old_mid_end] {
            out.push(format!("-{line}"));
        }
        for line in &new_lines[prefix..new_mid_end] {
            out.push(format!("+{line}"));
        }
        for line in &old_lines[old_mid_end..ctx_after_end_old] {
            out.push(format!(" {line}"));
        }
    }

    UnifiedDiff {
        file_path: path,
        added,
        removed,
        raw_diff: out.join("\n"),
    }
}

pub fn count_diff_deltas(raw_diff: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in raw_diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

pub fn render_diff_lines(raw_diff: &str, theme: &TuiTheme) -> Vec<Line<'static>> {
    raw_diff
        .lines()
        .map(|line| {
            let style = if line.starts_with("+++") || line.starts_with("---") {
                theme.diff_header
            } else if line.starts_with("@@") {
                theme.diff_hunk
            } else if line.starts_with('+') {
                theme.diff_add
            } else if line.starts_with('-') {
                theme.diff_del
            } else {
                theme.muted
            };
            Line::from(Span::styled(line.to_string(), style))
        })
        .collect()
}
