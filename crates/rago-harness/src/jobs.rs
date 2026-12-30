use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rago_core::RagoError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::sandbox::{SandboxBackend, SandboxExecSpec};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Completed { exit_code: i32 },
    TimedOut,
    Killed,
    Failed { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub job_id: String,
    pub command: String,
    pub state: JobState,
    pub stdout: String,
    pub stderr: String,
}

struct JobHandle {
    snapshot: JobSnapshot,
    cancel: CancellationToken,
}

/// Manages asynchronous background shell jobs started via `exec_command(background = true)`.
#[derive(Clone, Default)]
pub struct JobManager {
    jobs: Arc<Mutex<HashMap<String, JobHandle>>>,
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn_job(
        &self,
        backend: Arc<dyn SandboxBackend>,
        spec: SandboxExecSpec,
    ) -> Result<String, RagoError> {
        self.spawn_job_linked(backend, spec, CancellationToken::new())
    }

    /// Spawns a background job whose `CancellationToken` is linked as a child of `parent_cancel`
    /// so cancelling the parent run automatically terminates the background process (#56).
    pub fn spawn_job_linked(
        &self,
        backend: Arc<dyn SandboxBackend>,
        spec: SandboxExecSpec,
        parent_cancel: CancellationToken,
    ) -> Result<String, RagoError> {
        let job_id = format!("job_{}", Uuid::new_v4().simple());
        let cancel = parent_cancel.child_token();
        let snapshot = JobSnapshot {
            job_id: job_id.clone(),
            command: spec.command.clone(),
            state: JobState::Running,
            stdout: String::new(),
            stderr: String::new(),
        };

        {
            let mut guard = self
                .jobs
                .lock()
                .map_err(|_| RagoError::Internal("job manager lock poisoned".to_string()))?;
            guard.insert(
                job_id.clone(),
                JobHandle {
                    snapshot,
                    cancel: cancel.clone(),
                },
            );
        }

        let jobs_ref = Arc::clone(&self.jobs);
        let id_clone = job_id.clone();
        tokio::spawn(async move {
            let outcome = backend.exec(spec, cancel).await;
            if let Ok(mut guard) = jobs_ref.lock()
                && let Some(entry) = guard.get_mut(&id_clone)
            {
                match outcome {
                    Ok(out) => {
                        entry.snapshot.stdout = out.stdout;
                        entry.snapshot.stderr = out.stderr;
                        entry.snapshot.state = if out.timed_out {
                            JobState::TimedOut
                        } else {
                            JobState::Completed {
                                exit_code: out.exit_code,
                            }
                        };
                    }
                    Err(RagoError::Cancelled) => {
                        entry.snapshot.state = JobState::Killed;
                    }
                    Err(err) => {
                        entry.snapshot.state = JobState::Failed {
                            error: err.to_string(),
                        };
                    }
                }
            }
        });

        Ok(job_id)
    }

    pub fn status(&self, job_id: &str) -> Result<JobSnapshot, RagoError> {
        let guard = self
            .jobs
            .lock()
            .map_err(|_| RagoError::Internal("job manager lock poisoned".to_string()))?;
        guard
            .get(job_id)
            .map(|h| h.snapshot.clone())
            .ok_or_else(|| RagoError::ToolExecution {
                tool: "job_status".to_string(),
                reason: format!("unknown job_id '{job_id}'"),
            })
    }

    pub fn kill(&self, job_id: &str) -> Result<bool, RagoError> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| RagoError::Internal("job manager lock poisoned".to_string()))?;
        let handle = guard
            .get_mut(job_id)
            .ok_or_else(|| RagoError::ToolExecution {
                tool: "job_kill".to_string(),
                reason: format!("unknown job_id '{job_id}'"),
            })?;
        handle.cancel.cancel();
        if matches!(handle.snapshot.state, JobState::Running) {
            handle.snapshot.state = JobState::Killed;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
