use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use uuid::Uuid;

static ANSI_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\x1B(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\)|[@-Z\\-_])").ok()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedOutput {
    pub text: String,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
    pub original_bytes: usize,
}

/// Strips ANSI CSI/OSC terminal escape codes cleanly without mangling UTF-8 text.
pub fn strip_ansi(input: &str) -> String {
    match ANSI_RE.as_ref() {
        Some(re) => re.replace_all(input, "").into_owned(),
        None => input.to_string(),
    }
}

/// UTF-8 safe floor char boundary helper.
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Strips ANSI sequences and, if the output exceeds `max_bytes`, truncates safely at a UTF-8
/// character boundary and spills the full output to a file inside `spill_dir` (if provided).
pub fn process_output(raw: &str, max_bytes: usize, spill_dir: Option<&Path>) -> ProcessedOutput {
    let cleaned = strip_ansi(raw);
    let original_bytes = cleaned.len();

    if original_bytes <= max_bytes {
        return ProcessedOutput {
            text: cleaned,
            truncated: false,
            spill_path: None,
            original_bytes,
        };
    }

    let spill_path = spill_dir.and_then(|dir| {
        if std::fs::create_dir_all(dir).is_err() {
            return None;
        }
        let path = dir.join(format!("rago_output_{}.log", Uuid::new_v4()));
        std::fs::write(&path, cleaned.as_bytes()).ok()?;
        Some(path)
    });

    let cut = floor_char_boundary(&cleaned, max_bytes);
    let preview = &cleaned[..cut];
    let text = match &spill_path {
        Some(p) => format!(
            "{preview}\n\n[output truncated: showing {cut}/{original_bytes} bytes; full output saved to {}]",
            p.display()
        ),
        None => format!("{preview}\n\n[output truncated: showing {cut}/{original_bytes} bytes]"),
    };

    ProcessedOutput {
        text,
        truncated: true,
        spill_path,
        original_bytes,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn strips_ansi_colors_and_preserves_vietnamese() {
        let colored = "\x1b[32mThành công\x1b[0m: \x1b[1;34mkiểm thử xanh 🚀\x1b[0m";
        assert_eq!(strip_ansi(colored), "Thành công: kiểm thử xanh 🚀");
    }

    #[test]
    fn truncates_safely_on_vietnamese_utf8_and_spills_to_file() {
        let dir = tempdir().unwrap();
        let long_vn = "Tiếng Việt có dấu đầy đủ 🚀 ".repeat(50);
        let processed = process_output(&long_vn, 75, Some(dir.path()));

        assert!(processed.truncated);
        assert!(processed.original_bytes > 75);
        let spill = processed.spill_path.expect("spill file expected");
        assert!(spill.exists());
        assert_eq!(std::fs::read_to_string(spill).unwrap(), long_vn);
        assert!(processed.text.contains("output truncated"));
    }
}
