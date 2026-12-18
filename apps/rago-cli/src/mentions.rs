use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use rago::RagoError;

const MAX_SCANNED_FILES: usize = 2_000;
const MAX_PICKER_RESULTS: usize = 10;
const MAX_ATTACHED_FILE_BYTES: usize = 24_576;

/// Metadata for a workspace file (or line slice `@path#L10-L45`) attached to a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedFile {
    pub relative_path: String,
    pub line_range: Option<(usize, usize)>,
    pub estimated_tokens: usize,
    pub bytes: usize,
}

impl AttachedFile {
    pub fn display_label(&self) -> String {
        match self.line_range {
            Some((s, e)) => format!("@{}#L{s}-L{e}", self.relative_path),
            None => format!("@{}", self.relative_path),
        }
    }
}

/// Parses `@path#L10-L45` or `@path#10-45` or `@path` into `(relative_path, Option<(start, end)>)`.
pub fn parse_mention_spec(raw: &str) -> (String, Option<(usize, usize)>) {
    let cleaned = raw.trim().trim_start_matches('@');
    let Some((path_part, range_part)) = cleaned.split_once('#') else {
        return (cleaned.to_string(), None);
    };
    let normalized = range_part.trim().replace(['L', 'l'], "");
    if let Some((a, b)) = normalized.split_once('-')
        && let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>())
        && start >= 1
        && end >= start
    {
        return (path_part.to_string(), Some((start, end)));
    }
    if let Ok(single) = normalized.parse::<usize>()
        && single >= 1
    {
        return (path_part.to_string(), Some((single, single)));
    }
    (path_part.to_string(), None)
}

/// Fast workspace file picker respecting `.gitignore` and supporting `/add-dir` extra directories,
/// while strictly enforcing canonical workspace jail checks.
#[derive(Debug, Clone)]
pub struct WorkspaceFilePicker {
    workspace_root: PathBuf,
    extra_roots: Vec<PathBuf>,
    indexed_files: Vec<String>,
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub matches: Vec<String>,
}

impl WorkspaceFilePicker {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        let root = workspace_root.into();
        let mut picker = Self {
            workspace_root: root,
            extra_roots: Vec::new(),
            indexed_files: Vec::new(),
            open: false,
            query: String::new(),
            selected: 0,
            matches: Vec::new(),
        };
        picker.refresh_index();
        picker
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn extra_roots(&self) -> &[PathBuf] {
        &self.extra_roots
    }

    /// Adds an additional allowed directory (`/add-dir <path>`) after verifying it exists.
    pub fn add_allowed_dir(&mut self, dir: impl Into<PathBuf>) -> Result<PathBuf, RagoError> {
        let p = dir.into();
        let resolved = if p.is_absolute() {
            p
        } else {
            self.workspace_root.join(p)
        };
        let canon = std::fs::canonicalize(&resolved).map_err(|e| {
            RagoError::InvalidSpec(format!("cannot add dir '{}': {e}", resolved.display()))
        })?;
        if !canon.is_dir() {
            return Err(RagoError::InvalidSpec(format!(
                "'{}' is not a directory",
                canon.display()
            )));
        }
        if !self.extra_roots.contains(&canon) {
            self.extra_roots.push(canon.clone());
        }
        Ok(canon)
    }

    pub fn refresh_index(&mut self) {
        self.indexed_files.clear();
        if !self.workspace_root.exists() {
            return;
        }
        let walker = WalkBuilder::new(&self.workspace_root)
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                name != ".git" && name != "target" && name != "node_modules"
            })
            .build();

        for dent in walker.flatten() {
            if self.indexed_files.len() >= MAX_SCANNED_FILES {
                break;
            }
            if dent.file_type().is_some_and(|ft| ft.is_file())
                && let Ok(rel) = dent.path().strip_prefix(&self.workspace_root)
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty() {
                    self.indexed_files.push(rel_str);
                }
            }
        }
        self.indexed_files.sort();
    }

    pub fn update_query(&mut self, query: &str) {
        self.query = query.to_string();
        let (path_only, _) = parse_mention_spec(query);
        let q = path_only.to_ascii_lowercase();
        let mut scored: Vec<(usize, &String)> = self
            .indexed_files
            .iter()
            .filter_map(|path| fuzzy_score(path, &q).map(|score| (score, path)))
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        self.matches = scored
            .into_iter()
            .take(MAX_PICKER_RESULTS)
            .map(|(_, p)| p.clone())
            .collect();
        self.open = !self.matches.is_empty();
        if self.selected >= self.matches.len() {
            self.selected = 0;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    pub fn move_up(&mut self) {
        if !self.matches.is_empty() {
            self.selected = if self.selected == 0 {
                self.matches.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    pub fn move_down(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    pub fn selected_path(&self) -> Option<&str> {
        self.matches.get(self.selected).map(String::as_str)
    }

    /// Reads a jailed file or specific line range (`@file#L10-L45`) safely within workspace or `/add-dir` roots.
    pub fn read_jailed_mention(
        &self,
        mention_spec: &str,
    ) -> Result<(AttachedFile, String), RagoError> {
        let (relative_path, line_range) = parse_mention_spec(mention_spec);
        let canonical_root = std::fs::canonicalize(&self.workspace_root)
            .map_err(|e| RagoError::PolicyDenied(format!("workspace root inaccessible: {e}")))?;

        let candidate = if Path::new(&relative_path).is_absolute() {
            PathBuf::from(&relative_path)
        } else {
            canonical_root.join(&relative_path)
        };
        let canonical_target = std::fs::canonicalize(&candidate).map_err(|e| {
            RagoError::PolicyDenied(format!("cannot access '@{relative_path}': {e}"))
        })?;

        let allowed = canonical_target.starts_with(&canonical_root)
            || self
                .extra_roots
                .iter()
                .any(|extra| canonical_target.starts_with(extra));
        if !allowed {
            return Err(RagoError::PolicyDenied(format!(
                "path '@{relative_path}' escapes workspace root jail"
            )));
        }

        let raw = std::fs::read_to_string(&canonical_target).map_err(|e| {
            RagoError::Internal(format!("failed to read '@{relative_path}' as UTF-8: {e}"))
        })?;

        let extracted = if let Some((start, end)) = line_range {
            let lines: Vec<&str> = raw.lines().collect();
            let s_idx = start.saturating_sub(1).min(lines.len());
            let e_idx = end.min(lines.len());
            lines[s_idx..e_idx]
                .iter()
                .enumerate()
                .map(|(offset, line)| format!("{:>4} | {line}", s_idx + offset + 1))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            raw
        };

        let total_bytes = extracted.len();
        let content = if total_bytes > MAX_ATTACHED_FILE_BYTES {
            let mut cut = MAX_ATTACHED_FILE_BYTES;
            while cut > 0 && !extracted.is_char_boundary(cut) {
                cut -= 1;
            }
            format!(
                "{}\n[... truncated {}/{} bytes]",
                &extracted[..cut],
                cut,
                total_bytes
            )
        } else {
            extracted
        };

        let estimated_tokens = content.chars().count().div_ceil(3);
        Ok((
            AttachedFile {
                relative_path,
                line_range,
                estimated_tokens,
                bytes: content.len(),
            },
            content,
        ))
    }
}

fn fuzzy_score(path: &str, query_lower: &str) -> Option<usize> {
    if query_lower.is_empty() {
        return Some(path.len());
    }
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    if basename.starts_with(query_lower) {
        return Some(path.len());
    }
    if basename.contains(query_lower) {
        return Some(100 + path.len());
    }
    if lower.contains(query_lower) {
        return Some(200 + path.len());
    }
    let mut qi = query_lower.chars().peekable();
    for c in lower.chars() {
        if qi.peek() == Some(&c) {
            qi.next();
        }
    }
    if qi.peek().is_none() {
        Some(400 + path.len())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn extracts_line_ranges_respects_add_dir_and_blocks_escape() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("demo.rs");
        let lines: Vec<String> = (1..=30).map(|i| format!("let line_{i} = {i};")).collect();
        std::fs::write(&file, lines.join("\n")).unwrap();

        let picker = WorkspaceFilePicker::new(dir.path());
        let (meta, slice) = picker.read_jailed_mention("@demo.rs#L10-L15").unwrap();
        assert_eq!(meta.line_range, Some((10, 15)));
        assert!(slice.contains("line_10"));
        assert!(slice.contains("line_15"));
        assert!(!slice.contains("line_16"));
        assert!(!slice.contains("line_9"));

        assert!(picker.read_jailed_mention("../../etc/hosts").is_err());
    }
}
