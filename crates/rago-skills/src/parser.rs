use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use rago_core::RagoError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub pinned_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    pub frontmatter: SkillFrontmatter,
    pub body: String,
    pub root_dir: PathBuf,
    pub resources: Vec<String>,
    /// Deterministic `blake3` hex digest over `SKILL.md` + all bundled `scripts/` & `references/`.
    pub blake3_hash: String,
}

/// Parses a skill directory containing `SKILL.md` (YAML frontmatter + Markdown body)
/// and optional `scripts/` and `references/` subdirectories, computing a deterministic `blake3` hash.
pub fn parse_skill_dir(dir: impl AsRef<Path>) -> Result<ParsedSkill, RagoError> {
    let root_dir = std::fs::canonicalize(dir.as_ref()).map_err(|e| {
        RagoError::InvalidSpec(format!(
            "skill directory '{}' is not accessible: {e}",
            dir.as_ref().display()
        ))
    })?;
    let skill_md_path = root_dir.join("SKILL.md");
    let raw = std::fs::read_to_string(&skill_md_path).map_err(|e| {
        RagoError::InvalidSpec(format!(
            "missing or unreadable SKILL.md in '{}': {e}",
            root_dir.display()
        ))
    })?;

    let (frontmatter, body) = parse_skill_markdown(&raw)?;
    if frontmatter.name.trim().is_empty()
        || !frontmatter
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(RagoError::InvalidSpec(format!(
            "invalid skill name '{}': must be lowercase alphanumeric with '-' or '_'",
            frontmatter.name
        )));
    }
    if frontmatter.description.trim().is_empty() {
        return Err(RagoError::InvalidSpec(format!(
            "skill '{}' must have a non-empty description",
            frontmatter.name
        )));
    }

    let mut resources = Vec::new();
    for subdir in ["scripts", "references", "examples", "resources"] {
        let sub_path = root_dir.join(subdir);
        if sub_path.is_dir() {
            for entry in WalkBuilder::new(&sub_path).hidden(false).build().flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                if let Ok(canon) = std::fs::canonicalize(entry.path())
                    && canon.starts_with(&root_dir)
                    && let Ok(rel) = canon.strip_prefix(&root_dir)
                {
                    resources.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    resources.sort();
    resources.dedup();

    let blake3_hash = compute_skill_blake3(&root_dir, &resources)?;

    // Fail-closed if SKILL.md declares a self-pinned hash that does not match.
    if let Some(ref pinned) = frontmatter.pinned_hash
        && !pinned.eq_ignore_ascii_case(&blake3_hash)
    {
        return Err(RagoError::PolicyDenied(format!(
            "skill '{}' blake3 hash mismatch: pinned={}, actual={}",
            frontmatter.name, pinned, blake3_hash
        )));
    }

    Ok(ParsedSkill {
        frontmatter,
        body,
        root_dir,
        resources,
        blake3_hash,
    })
}

/// Splits YAML frontmatter (`---` ... `---`) from Markdown body.
pub fn parse_skill_markdown(raw: &str) -> Result<(SkillFrontmatter, String), RagoError> {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return Err(RagoError::InvalidSpec(
            "SKILL.md must begin with YAML frontmatter delimited by '---'".to_string(),
        ));
    };

    let (yaml_part, body_part) = if let Some(idx) = rest.find("\n---") {
        let yaml = &rest[..idx];
        let after = &rest[idx + 4..];
        let body = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
        (yaml, body)
    } else {
        return Err(RagoError::InvalidSpec(
            "SKILL.md YAML frontmatter is missing closing '---'".to_string(),
        ));
    };

    let frontmatter: SkillFrontmatter = serde_yaml_ng::from_str(yaml_part)?;
    Ok((frontmatter, body_part.trim().to_string()))
}

fn compute_skill_blake3(root_dir: &Path, resources: &[String]) -> Result<String, RagoError> {
    let mut hasher = blake3::Hasher::new();

    let skill_bytes = std::fs::read(root_dir.join("SKILL.md"))
        .map_err(|e| RagoError::Internal(format!("failed reading SKILL.md for hashing: {e}")))?;
    hasher.update(b"SKILL.md\0");
    hasher.update(&(skill_bytes.len() as u64).to_le_bytes());
    hasher.update(&skill_bytes);

    for rel in resources {
        let bytes = std::fs::read(root_dir.join(rel)).map_err(|e| {
            RagoError::Internal(format!(
                "failed reading skill resource '{rel}' for hashing: {e}"
            ))
        })?;
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }

    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn parses_skill_markdown_and_computes_deterministic_blake3() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: vn-legal-check\ndescription: Kiểm tra trích dẫn văn bản pháp quy.\nversion: \"1.0.0\"\n---\n\n# Hướng dẫn\nBước 1: Đọc văn bản.\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("references")).unwrap();
        std::fs::write(
            dir.path().join("references/rules.md"),
            "Điều 1: Quy định chung",
        )
        .unwrap();

        let s1 = parse_skill_dir(dir.path()).unwrap();
        let s2 = parse_skill_dir(dir.path()).unwrap();
        assert_eq!(s1.frontmatter.name, "vn-legal-check");
        assert_eq!(s1.frontmatter.version.as_deref(), Some("1.0.0"));
        assert_eq!(s1.resources, vec!["references/rules.md"]);
        assert_eq!(s1.blake3_hash, s2.blake3_hash);
        assert_eq!(s1.blake3_hash.len(), 64);

        // Changing 1 byte in a bundled resource changes blake3 digest immediately!
        std::fs::write(
            dir.path().join("references/rules.md"),
            "Điều 2: Quy định chung",
        )
        .unwrap();
        let s3 = parse_skill_dir(dir.path()).unwrap();
        assert_ne!(s1.blake3_hash, s3.blake3_hash);
    }

    #[test]
    fn rejects_missing_frontmatter_or_invalid_name() {
        assert!(parse_skill_markdown("# No frontmatter").is_err());

        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: Bad Name!\ndescription: Invalid\n---\nBody\n",
        )
        .unwrap();
        assert!(parse_skill_dir(dir.path()).is_err());
    }
}
