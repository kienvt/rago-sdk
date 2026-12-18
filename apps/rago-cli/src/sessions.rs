use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rago::RagoError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Snapshot of a single workspace file before an agent edit (for `/rewind` & `Esc Esc` rollback).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub relative_path: String,
    /// `Some(content)` if file existed before edit; `None` if file was newly created.
    pub previous_content: Option<String>,
}

/// Conversation + workspace checkpoint captured before each turn/mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    pub id: String,
    pub turn_index: usize,
    pub created_at: DateTime<Utc>,
    pub summary: String,
    pub message_count: usize,
    pub file_snapshots: Vec<FileSnapshot>,
}

/// Stored session metadata supporting `/sessions`, `/resume`, `/fork`, and `/rewind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub title: String,
    pub parent_session_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub checkpoints: Vec<TurnCheckpoint>,
}

/// Manages local sessions, conversation forking (`/fork`), and workspace-jailed rewind (`/rewind` / `Esc Esc`).
#[derive(Debug, Clone)]
pub struct SessionManager {
    sessions: BTreeMap<String, SessionRecord>,
    active_session_id: String,
}

impl SessionManager {
    pub fn new(initial_title: impl Into<String>) -> Self {
        let sid = format!("s_{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now();
        let rec = SessionRecord {
            session_id: sid.clone(),
            title: initial_title.into(),
            parent_session_id: None,
            created_at: now,
            updated_at: now,
            checkpoints: Vec::new(),
        };
        let mut sessions = BTreeMap::new();
        sessions.insert(sid.clone(), rec);
        Self {
            sessions,
            active_session_id: sid,
        }
    }

    pub fn active_id(&self) -> &str {
        &self.active_session_id
    }

    pub fn active(&self) -> Option<&SessionRecord> {
        self.sessions.get(&self.active_session_id)
    }

    pub fn list(&self) -> Vec<&SessionRecord> {
        self.sessions.values().collect()
    }

    pub fn create_new(&mut self, title: impl Into<String>) -> String {
        let sid = format!("s_{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now();
        self.sessions.insert(
            sid.clone(),
            SessionRecord {
                session_id: sid.clone(),
                title: title.into(),
                parent_session_id: None,
                created_at: now,
                updated_at: now,
                checkpoints: Vec::new(),
            },
        );
        self.active_session_id = sid.clone();
        sid
    }

    pub fn switch_to(&mut self, session_id_or_prefix: &str) -> Result<&SessionRecord, RagoError> {
        let q = session_id_or_prefix.trim();
        let found = self
            .sessions
            .keys()
            .find(|k| k.as_str() == q || k.starts_with(q))
            .cloned()
            .ok_or_else(|| RagoError::Storage(format!("session '{q}' not found")))?;
        self.active_session_id = found;
        self.sessions
            .get(&self.active_session_id)
            .ok_or_else(|| RagoError::Storage("active session missing".to_string()))
    }

    /// Forks the active session into a brand-new independent branch (`/fork [name]`).
    pub fn fork_active(&mut self, name: Option<String>) -> Result<String, RagoError> {
        let current = self
            .active()
            .cloned()
            .ok_or_else(|| RagoError::Storage("no active session to fork".to_string()))?;
        let new_id = format!("s_{}", &Uuid::new_v4().to_string()[..8]);
        let title = name.unwrap_or_else(|| format!("{} (fork)", current.title));
        let now = Utc::now();
        self.sessions.insert(
            new_id.clone(),
            SessionRecord {
                session_id: new_id.clone(),
                title,
                parent_session_id: Some(current.session_id),
                created_at: now,
                updated_at: now,
                checkpoints: current.checkpoints,
            },
        );
        self.active_session_id = new_id.clone();
        Ok(new_id)
    }

    /// Captures a checkpoint before executing a turn or file edit, snapshotting any target workspace files.
    pub fn record_checkpoint(
        &mut self,
        summary: impl Into<String>,
        message_count: usize,
        workspace_root: &Path,
        tracked_files: &[String],
    ) -> Result<TurnCheckpoint, RagoError> {
        let mut snapshots = Vec::new();
        let canonical_root = std::fs::canonicalize(workspace_root).ok();

        for rel in tracked_files {
            if let Some(ref root) = canonical_root {
                let candidate = root.join(rel);
                if candidate.exists() {
                    if let Ok(canon) = std::fs::canonicalize(&candidate)
                        && canon.starts_with(root)
                        && let Ok(content) = std::fs::read_to_string(&canon)
                    {
                        snapshots.push(FileSnapshot {
                            relative_path: rel.clone(),
                            previous_content: Some(content),
                        });
                    }
                } else {
                    snapshots.push(FileSnapshot {
                        relative_path: rel.clone(),
                        previous_content: None,
                    });
                }
            }
        }

        let active = self
            .sessions
            .get_mut(&self.active_session_id)
            .ok_or_else(|| RagoError::Storage("no active session".to_string()))?;
        let turn_index = active.checkpoints.len() + 1;
        let cp = TurnCheckpoint {
            id: format!("chk_{turn_index}"),
            turn_index,
            created_at: Utc::now(),
            summary: summary.into(),
            message_count,
            file_snapshots: snapshots,
        };
        active.checkpoints.push(cp.clone());
        active.updated_at = Utc::now();
        Ok(cp)
    }

    /// Rewinds the active session back to `checkpoint_id` (or the latest checkpoint when `None`),
    /// restoring all snapshotted workspace files safely inside `workspace_root`!
    pub fn rewind(
        &mut self,
        checkpoint_id: Option<&str>,
        workspace_root: &Path,
    ) -> Result<(TurnCheckpoint, usize), RagoError> {
        let canonical_root = std::fs::canonicalize(workspace_root)
            .map_err(|e| RagoError::PolicyDenied(format!("workspace root invalid: {e}")))?;

        let active = self
            .sessions
            .get_mut(&self.active_session_id)
            .ok_or_else(|| RagoError::Storage("no active session".to_string()))?;

        let target_idx = match checkpoint_id {
            Some(id) => active
                .checkpoints
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| RagoError::Storage(format!("checkpoint '{id}' not found")))?,
            None => active.checkpoints.len().checked_sub(1).ok_or_else(|| {
                RagoError::Storage("no checkpoints available to rewind".to_string())
            })?,
        };

        // Roll back file snapshots in reverse order from newest down to target_idx.
        let mut restored_files = 0usize;
        for cp in active.checkpoints[target_idx..].iter().rev() {
            for snap in &cp.file_snapshots {
                let target_path = sanitize_jailed_target(&canonical_root, &snap.relative_path)?;
                match &snap.previous_content {
                    Some(prev) => {
                        if let Some(parent) = target_path.parent() {
                            std::fs::create_dir_all(parent).map_err(|e| {
                                RagoError::Storage(format!("rewind mkdir failed: {e}"))
                            })?;
                        }
                        std::fs::write(&target_path, prev)
                            .map_err(|e| RagoError::Storage(format!("rewind write failed: {e}")))?;
                        restored_files += 1;
                    }
                    None => {
                        if target_path.exists() {
                            std::fs::remove_file(&target_path).map_err(|e| {
                                RagoError::Storage(format!("rewind remove failed: {e}"))
                            })?;
                            restored_files += 1;
                        }
                    }
                }
            }
        }

        let target_cp = active.checkpoints[target_idx].clone();
        active.checkpoints.truncate(target_idx);
        active.updated_at = Utc::now();
        Ok((target_cp, restored_files))
    }
}

fn sanitize_jailed_target(
    canonical_root: &Path,
    relative_path: &str,
) -> Result<PathBuf, RagoError> {
    if relative_path.contains("..") || Path::new(relative_path).is_absolute() {
        return Err(RagoError::PolicyDenied(format!(
            "rewind path '{relative_path}' escapes workspace jail"
        )));
    }
    let joined = canonical_root.join(relative_path);
    if joined.exists() {
        let canon = std::fs::canonicalize(&joined).map_err(|e| {
            RagoError::PolicyDenied(format!("cannot canonicalize rewind path: {e}"))
        })?;
        if !canon.starts_with(canonical_root) {
            return Err(RagoError::PolicyDenied(format!(
                "rewind target '{relative_path}' escapes workspace jail"
            )));
        }
        Ok(canon)
    } else {
        Ok(joined)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn fork_and_rewind_restore_workspace_file_snapshot_cleanly() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn v1() {}\n").unwrap();

        let mut mgr = SessionManager::new("main");
        let cp = mgr
            .record_checkpoint("before edit", 2, dir.path(), &["lib.rs".to_string()])
            .unwrap();

        // Simulate bad agent edit.
        std::fs::write(&file, "BROKEN CODE!!!").unwrap();

        // Fork preserves parent history before rewind.
        let orig_id = mgr.active_id().to_string();
        let fork_id = mgr.fork_active(Some("experiment".to_string())).unwrap();
        assert_ne!(orig_id, fork_id);

        // Rewind restores lib.rs back to v1!
        let (rewound, restored_count) = mgr.rewind(Some(&cp.id), dir.path()).unwrap();
        assert_eq!(rewound.message_count, 2);
        assert_eq!(restored_count, 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "pub fn v1() {}\n");
    }
}
