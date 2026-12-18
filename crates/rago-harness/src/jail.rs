use std::path::{Component, Path, PathBuf};

use rago_core::RagoError;

/// Strict Workspace Root Jail that canonicalizes paths and rejects any directory traversal (`..`)
/// or symlink escape pointing outside the canonical workspace root.
#[derive(Debug, Clone)]
pub struct WorkspaceJail {
    canonical_root: PathBuf,
}

impl WorkspaceJail {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, RagoError> {
        let canonical_root = std::fs::canonicalize(root.as_ref()).map_err(|e| {
            RagoError::PolicyDenied(format!(
                "workspace root '{}' is not accessible: {e}",
                root.as_ref().display()
            ))
        })?;
        if !canonical_root.is_dir() {
            return Err(RagoError::PolicyDenied(
                "workspace root must be an existing directory".to_string(),
            ));
        }
        Ok(Self { canonical_root })
    }

    pub fn root(&self) -> &Path {
        &self.canonical_root
    }

    /// Resolves an existing file or directory path inside the jail.
    /// Rejects NUL bytes, path traversal outside root, and symlinks pointing outside root.
    pub fn resolve_existing(&self, requested: &str) -> Result<PathBuf, RagoError> {
        validate_raw_input(requested)?;
        let candidate = self.join_candidate(requested);
        let canonical =
            std::fs::canonicalize(&candidate).map_err(|e| RagoError::ToolExecution {
                tool: "workspace_jail".to_string(),
                reason: format!("cannot resolve path '{requested}': {e}"),
            })?;
        self.assert_within_root(&canonical, requested)?;
        Ok(canonical)
    }

    /// Resolves a path intended for writing (target file or intermediate subdirectories
    /// may not exist yet). Canonicalizes the deepest existing ancestor to prevent symlink
    /// escapes through parent directories.
    pub fn resolve_for_write(&self, requested: &str) -> Result<PathBuf, RagoError> {
        validate_raw_input(requested)?;
        let candidate = self.join_candidate(requested);

        if candidate.exists() || candidate.symlink_metadata().is_ok() {
            // If a symlink already exists at the target path (even a dangling symlink),
            // verify its resolved target is strictly inside the jail.
            let meta = std::fs::symlink_metadata(&candidate).map_err(|e| {
                RagoError::PolicyDenied(format!("cannot inspect target '{requested}': {e}"))
            })?;
            if meta.file_type().is_symlink() {
                let target = std::fs::canonicalize(&candidate).map_err(|_| {
                    RagoError::PolicyDenied(format!(
                        "symlink target '{requested}' escapes workspace or is dangling"
                    ))
                })?;
                self.assert_within_root(&target, requested)?;
                return Ok(target);
            }
            let canonical = std::fs::canonicalize(&candidate).map_err(|e| {
                RagoError::PolicyDenied(format!("cannot canonicalize '{requested}': {e}"))
            })?;
            self.assert_within_root(&canonical, requested)?;
            return Ok(canonical);
        }

        // Walk upward to find the deepest existing ancestor, collecting non-existent tail components.
        let mut cur = candidate.as_path();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !cur.exists() {
            let Some(name) = cur.file_name() else {
                return Err(RagoError::PolicyDenied(format!(
                    "path '{requested}' escapes workspace root"
                )));
            };
            tail.push(name.to_os_string());
            let Some(parent) = cur.parent() else {
                return Err(RagoError::PolicyDenied(format!(
                    "path '{requested}' escapes workspace root"
                )));
            };
            cur = parent;
        }

        let canonical_ancestor = std::fs::canonicalize(cur).map_err(|e| {
            RagoError::PolicyDenied(format!(
                "cannot canonicalize ancestor of '{requested}': {e}"
            ))
        })?;
        self.assert_within_root(&canonical_ancestor, requested)?;

        let mut resolved = canonical_ancestor;
        for part in tail.into_iter().rev() {
            if part == ".." || part == "." {
                return Err(RagoError::PolicyDenied(format!(
                    "illegal path component in '{requested}'"
                )));
            }
            resolved.push(part);
        }
        self.assert_within_root(&resolved, requested)?;
        Ok(resolved)
    }

    fn join_candidate(&self, requested: &str) -> PathBuf {
        let path = Path::new(requested);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            // Normalize lexical `..` relative to root so we still catch any escape deterministically.
            self.canonical_root.join(path)
        }
    }

    fn assert_within_root(&self, path: &Path, requested: &str) -> Result<(), RagoError> {
        // Also ensure no `ParentDir` components remain after canonicalization.
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(RagoError::PolicyDenied(format!(
                "path '{requested}' contains forbidden traversal"
            )));
        }
        if !path.starts_with(&self.canonical_root) {
            return Err(RagoError::PolicyDenied(format!(
                "path '{requested}' escapes workspace root jail"
            )));
        }
        Ok(())
    }
}

fn validate_raw_input(requested: &str) -> Result<(), RagoError> {
    if requested.trim().is_empty() {
        return Err(RagoError::PolicyDenied(
            "path argument must not be empty".to_string(),
        ));
    }
    if requested.contains('\0') {
        return Err(RagoError::PolicyDenied(
            "path argument contains forbidden NUL byte".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn allows_valid_relative_and_nested_new_paths() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "hi").unwrap();
        let jail = WorkspaceJail::new(dir.path()).unwrap();

        let existing = jail.resolve_existing("hello.txt").unwrap();
        assert!(existing.starts_with(jail.root()));

        let new_file = jail.resolve_for_write("sub/dir/new.rs").unwrap();
        assert!(new_file.starts_with(jail.root()));
    }

    #[test]
    fn blocks_dotdot_traversal_and_absolute_escape_and_nul() {
        let dir = tempdir().unwrap();
        let jail = WorkspaceJail::new(dir.path()).unwrap();

        assert!(jail.resolve_existing("../../etc/hosts").is_err());
        assert!(jail.resolve_existing("/etc/hosts").is_err());
        assert!(jail.resolve_for_write("../../tmp/pwned.txt").is_err());
        assert!(jail.resolve_for_write("/tmp/outside_rago.txt").is_err());
        assert!(jail.resolve_existing("foo\0bar").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn blocks_direct_and_parent_symlink_escape() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        let secret_file = outside.path().join("secret.txt");
        std::fs::write(&secret_file, "TOP_SECRET").unwrap();

        let workspace = tempdir().unwrap();
        let jail = WorkspaceJail::new(workspace.path()).unwrap();

        // Direct file symlink pointing outside workspace
        symlink(&secret_file, workspace.path().join("evil_link.txt")).unwrap();
        assert!(jail.resolve_existing("evil_link.txt").is_err());
        assert!(jail.resolve_for_write("evil_link.txt").is_err());

        // Directory symlink pointing outside workspace -> writing a new file inside it MUST fail!
        symlink(outside.path(), workspace.path().join("evil_dir")).unwrap();
        assert!(jail.resolve_for_write("evil_dir/new_escape.txt").is_err());

        // Safe internal symlink inside workspace is allowed
        let internal = workspace.path().join("safe.txt");
        std::fs::write(&internal, "ok").unwrap();
        symlink(&internal, workspace.path().join("safe_link.txt")).unwrap();
        assert!(jail.resolve_existing("safe_link.txt").is_ok());
    }
}
