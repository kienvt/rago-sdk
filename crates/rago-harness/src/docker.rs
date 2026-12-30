use std::collections::HashMap;

use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, KillContainerOptionsBuilder, LogsOptionsBuilder,
    RemoveContainerOptionsBuilder, StartContainerOptionsBuilder, WaitContainerOptionsBuilder,
};
use futures::StreamExt;
use rago_core::RagoError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::sandbox::{SandboxBackend, SandboxExecOutput, SandboxExecSpec, scrubbed_env};

/// Hardened container configuration for `DockerSandbox`.
#[derive(Debug, Clone)]
pub struct DockerSandboxConfig {
    /// Base container image (defaults to `alpine:3.20`).
    pub image: String,
    /// Memory limit in bytes (defaults to 512 MiB).
    pub memory_bytes: i64,
    /// CPU quota in nano-CPUs (1_000_000_000 = 1 vCPU).
    pub nano_cpus: i64,
    /// Maximum PIDs inside the container to prevent fork bombs.
    pub pids_limit: i64,
    /// Mount root filesystem read-only (recommended `true`).
    pub read_only_rootfs: bool,
    /// Writable `/tmp` tmpfs size in MiB.
    pub tmpfs_size_mb: u64,
    /// When `true`, ALWAYS enforces `--network=none` regardless of `spec.network_allowed` (Air-Gapped lock).
    pub air_gapped_only: bool,
}

impl Default for DockerSandboxConfig {
    fn default() -> Self {
        Self {
            image: "alpine:3.20".to_string(),
            memory_bytes: 512 * 1024 * 1024,
            nano_cpus: 1_000_000_000,
            pids_limit: 128,
            read_only_rootfs: true,
            tmpfs_size_mb: 64,
            air_gapped_only: false,
        }
    }
}

/// Pure, deterministic builder for a hardened `ContainerCreateBody` so security invariants
/// (`readonly_rootfs`, `network_mode=none`, `cap_drop=ALL`, `no-new-privileges`, cgroups, env scrub)
/// can be verified with unit tests even without a running Docker daemon.
pub fn build_docker_container_spec(
    cfg: &DockerSandboxConfig,
    spec: &SandboxExecSpec,
) -> ContainerCreateBody {
    let canonical_ws =
        std::fs::canonicalize(&spec.workspace_root).unwrap_or_else(|_| spec.workspace_root.clone());
    let ws_str = canonical_ws.to_string_lossy().into_owned();

    // Scrub environment: never forward API keys or host secrets into containers.
    let env_map = scrubbed_env(&canonical_ws, &spec.extra_env);
    let env_list: Vec<String> = env_map
        .into_iter()
        .map(|(k, v)| {
            if k == "HOME" || k == "TMPDIR" {
                format!("{k}=/tmp")
            } else {
                format!("{k}={v}")
            }
        })
        .collect();

    let network_mode = if cfg.air_gapped_only || !spec.network_allowed {
        "none".to_string()
    } else {
        "bridge".to_string()
    };

    let mut tmpfs = HashMap::new();
    tmpfs.insert(
        "/tmp".to_string(),
        format!("rw,noexec,nosuid,size={}m", cfg.tmpfs_size_mb.max(4)),
    );

    let host_config = HostConfig {
        binds: Some(vec![format!("{ws_str}:/workspace:rw")]),
        readonly_rootfs: Some(cfg.read_only_rootfs),
        network_mode: Some(network_mode),
        memory: Some(cfg.memory_bytes.max(16 * 1024 * 1024)),
        memory_swap: Some(cfg.memory_bytes.max(16 * 1024 * 1024)),
        nano_cpus: Some(cfg.nano_cpus.max(100_000_000)),
        pids_limit: Some(cfg.pids_limit.max(16)),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges:true".to_string()]),
        tmpfs: Some(tmpfs),
        auto_remove: Some(false),
        ..Default::default()
    };

    let working_dir = crate::sandbox::sandbox_container_cwd(spec);
    ContainerCreateBody {
        image: Some(cfg.image.clone()),
        cmd: Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            spec.command.clone(),
        ]),
        working_dir: Some(working_dir),
        env: Some(env_list),
        network_disabled: Some(cfg.air_gapped_only || !spec.network_allowed),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(spec.use_pty),
        host_config: Some(host_config),
        ..Default::default()
    }
}

/// Container-level OS sandbox (`bollard`) enforcing read-only rootfs, `--network=none`
/// for offline/Air-Gapped runs, dropped Linux capabilities, and strict cgroups CPU/RAM/PID limits.
#[derive(Debug, Clone)]
pub struct DockerSandbox {
    config: DockerSandboxConfig,
}

impl Default for DockerSandbox {
    fn default() -> Self {
        Self::new(DockerSandboxConfig::default())
    }
}

impl DockerSandbox {
    pub fn new(config: DockerSandboxConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &DockerSandboxConfig {
        &self.config
    }
}

#[async_trait]
impl SandboxBackend for DockerSandbox {
    fn backend_name(&self) -> &'static str {
        "docker"
    }

    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError> {
        let docker =
            Docker::connect_with_local_defaults().map_err(|e| RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed connecting to docker daemon: {e}"),
            })?;

        let container_name = format!("rago-sbx-{}", Uuid::new_v4().simple());
        let create_opts = CreateContainerOptionsBuilder::new()
            .name(&container_name)
            .build();
        let body = build_docker_container_spec(&self.config, &spec);

        let created = docker
            .create_container(Some(create_opts), body)
            .await
            .map_err(|e| RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed creating docker sandbox container: {e}"),
            })?;
        let container_id = created.id;

        if let Err(e) = docker
            .start_container(
                &container_id,
                Some(StartContainerOptionsBuilder::new().build()),
            )
            .await
        {
            cleanup_container(&docker, &container_id).await;
            return Err(RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed starting docker sandbox container: {e}"),
            });
        }

        let mut wait_stream = docker.wait_container(
            &container_id,
            Some(
                WaitContainerOptionsBuilder::new()
                    .condition("not-running")
                    .build(),
            ),
        );

        let (exit_code, timed_out) = tokio::select! {
            _ = cancel.cancelled() => {
                cleanup_container(&docker, &container_id).await;
                return Err(RagoError::Cancelled);
            }
            _ = tokio::time::sleep(spec.timeout) => {
                let _ = docker.kill_container(&container_id, Some(KillContainerOptionsBuilder::new().build())).await;
                (-1i32, true)
            }
            next = wait_stream.next() => {
                match next {
                    Some(Ok(resp)) => (i32::try_from(resp.status_code).unwrap_or(-1), false),
                    Some(Err(e)) => {
                        cleanup_container(&docker, &container_id).await;
                        return Err(RagoError::ToolExecution {
                            tool: "exec_command".to_string(),
                            reason: format!("docker wait error: {e}"),
                        });
                    }
                    None => (-1, false),
                }
            }
        };

        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut log_stream = docker.logs(
            &container_id,
            Some(
                LogsOptionsBuilder::new()
                    .stdout(true)
                    .stderr(true)
                    .follow(false)
                    .build(),
            ),
        );
        while let Some(chunk_res) = log_stream.next().await {
            if let Ok(chunk) = chunk_res {
                match chunk {
                    LogOutput::StdOut { message } | LogOutput::Console { message } => {
                        stdout.push_str(&String::from_utf8_lossy(&message));
                    }
                    LogOutput::StdErr { message } => {
                        stderr.push_str(&String::from_utf8_lossy(&message));
                    }
                    LogOutput::StdIn { .. } => {}
                }
            }
        }

        cleanup_container(&docker, &container_id).await;

        Ok(SandboxExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out,
            backend: self.backend_name().to_string(),
        })
    }
}

async fn cleanup_container(docker: &Docker, id: &str) {
    let _ = docker
        .kill_container(id, Some(KillContainerOptionsBuilder::new().build()))
        .await;
    let _ = docker
        .remove_container(
            id,
            Some(
                RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .v(true)
                    .build(),
            ),
        )
        .await;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn docker_container_spec_enforces_hardening_cgroups_air_gap_and_env_scrub() {
        let dir = tempdir().unwrap();
        let mut extra = BTreeMap::new();
        extra.insert(
            "OPENAI_API_KEY".to_string(),
            "sk-secret-do-not-leak".to_string(),
        );
        extra.insert("SAFE_VAR".to_string(), "ok".to_string());

        let spec = SandboxExecSpec {
            workspace_root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            command: "echo hello".to_string(),
            extra_env: extra,
            network_allowed: true,
            timeout: Duration::from_secs(10),
            use_pty: false,
        };

        // Air-gapped config MUST override `network_allowed: true` -> `--network=none`!
        let cfg = DockerSandboxConfig {
            air_gapped_only: true,
            ..Default::default()
        };
        let body = build_docker_container_spec(&cfg, &spec);
        let hc = body.host_config.expect("host_config must be set");

        assert_eq!(hc.readonly_rootfs, Some(true));
        assert_eq!(hc.network_mode.as_deref(), Some("none"));
        assert_eq!(body.network_disabled, Some(true));
        assert_eq!(hc.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(
            hc.security_opt,
            Some(vec!["no-new-privileges:true".to_string()])
        );
        assert_eq!(hc.memory, Some(512 * 1024 * 1024));
        assert_eq!(hc.nano_cpus, Some(1_000_000_000));
        assert_eq!(hc.pids_limit, Some(128));

        let env = body.env.unwrap_or_default();
        assert!(
            !env.iter()
                .any(|e| e.contains("OPENAI_API_KEY") || e.contains("sk-secret")),
            "secrets must be scrubbed from docker env"
        );
        assert!(env.iter().any(|e| e == "SAFE_VAR=ok"));
    }

    #[test]
    fn docker_container_spec_allows_bridge_only_when_not_air_gapped_and_requested() {
        let dir = tempdir().unwrap();
        let spec = SandboxExecSpec {
            workspace_root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            command: "ls".to_string(),
            extra_env: BTreeMap::new(),
            network_allowed: true,
            timeout: Duration::from_secs(5),
            use_pty: false,
        };
        let cfg = DockerSandboxConfig::default();
        let body = build_docker_container_spec(&cfg, &spec);
        assert_eq!(
            body.host_config.unwrap().network_mode.as_deref(),
            Some("bridge")
        );
        assert_eq!(body.network_disabled, Some(false));
    }
}
