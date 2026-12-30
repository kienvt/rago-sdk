use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use rago_core::RagoError;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Specification for executing a shell command inside a `SandboxBackend`.
#[derive(Debug, Clone)]
pub struct SandboxExecSpec {
    pub workspace_root: PathBuf,
    pub cwd: PathBuf,
    pub command: String,
    pub extra_env: BTreeMap<String, String>,
    pub network_allowed: bool,
    pub timeout: Duration,
    pub use_pty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub backend: String,
}

/// Builds a strictly scrubbed environment map (`env_clear()` + safe allowlist).
/// Parent secrets (`OPENAI_API_KEY`, `DATABASE_URL`, `AWS_*`, etc.) are NEVER inherited.
pub fn scrubbed_env(
    workspace_root: &Path,
    extra_allowlist: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let safe_path = std::env::var("PATH")
        .unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string());
    env.insert("PATH".to_string(), safe_path);
    env.insert("LANG".to_string(), "C.UTF-8".to_string());
    env.insert("LC_ALL".to_string(), "C.UTF-8".to_string());
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert(
        "HOME".to_string(),
        workspace_root.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMPDIR".to_string(),
        workspace_root.to_string_lossy().into_owned(),
    );

    for (k, v) in extra_allowlist {
        // Defense-in-depth: reject obvious secret env keys even if passed accidentally.
        let upper = k.to_ascii_uppercase();
        if upper.contains("API_KEY")
            || upper.contains("SECRET")
            || upper.contains("PASSWORD")
            || upper.contains("TOKEN")
        {
            continue;
        }
        env.insert(k.clone(), v.clone());
    }
    env
}

/// Pluggable OS-level execution sandbox contract (`Direct`, macOS `Seatbelt`, Linux `Bubblewrap`).
#[async_trait]
pub trait SandboxBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;

    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError>;
}

/// Direct process-group isolated sandbox (cross-platform fallback with env scrubbing,
/// `setsid`/`killpg` process-tree cleanup, and optional `portable-pty` support).
#[derive(Debug, Default, Clone, Copy)]
pub struct DirectSandbox;

#[async_trait]
impl SandboxBackend for DirectSandbox {
    fn backend_name(&self) -> &'static str {
        "direct"
    }

    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError> {
        let env = scrubbed_env(&spec.workspace_root, &spec.extra_env);
        if spec.use_pty {
            return exec_in_pty(spec, env, cancel, self.backend_name()).await;
        }
        exec_process_group(
            "/bin/sh",
            &["-c".to_string(), spec.command.clone()],
            &spec.cwd,
            &env,
            spec.timeout,
            cancel,
            self.backend_name(),
        )
        .await
    }
}

/// Generates a strict macOS Seatbelt (`.sb`) profile restricting file writes and workspace reads
/// to `canonical_workspace_root`, and denying network access unless `network_allowed == true`.
pub fn build_seatbelt_profile(canonical_workspace_root: &Path, network_allowed: bool) -> String {
    let ws = escape_seatbelt_path(canonical_workspace_root);
    let net_rule = if network_allowed {
        "(allow network*)"
    } else {
        "(deny network*)"
    };
    format!(
        r#"(version 1)
(deny default)
(allow process-exec)
(allow process-fork)
(allow process-info* (target same-sandbox))
(allow signal (target same-sandbox))
(allow sysctl-read)
(allow mach-lookup)
(allow file-read-metadata)
(allow file-read*
    (literal "/")
    (subpath "/usr")
    (subpath "/bin")
    (subpath "/sbin")
    (subpath "/System")
    (subpath "/Library")
    (subpath "/private/var/db")
    (subpath "/private/var/select")
    (subpath "/dev")
    (subpath "/opt/homebrew")
    (subpath "{ws}")
)
(allow file-write*
    (subpath "{ws}")
    (literal "/dev/null")
    (literal "/dev/tty")
)
{net_rule}
"#
    )
}

fn escape_seatbelt_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// macOS Seatbelt OS sandbox using `/usr/bin/sandbox-exec`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SeatbeltSandbox;

#[async_trait]
impl SandboxBackend for SeatbeltSandbox {
    fn backend_name(&self) -> &'static str {
        "seatbelt"
    }

    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (spec, cancel);
            Err(RagoError::PolicyDenied(
                "SeatbeltSandbox is only supported on macOS".to_string(),
            ))
        }
        #[cfg(target_os = "macos")]
        {
            let canonical_ws =
                std::fs::canonicalize(&spec.workspace_root).unwrap_or(spec.workspace_root.clone());
            let profile = build_seatbelt_profile(&canonical_ws, spec.network_allowed);
            let env = scrubbed_env(&canonical_ws, &spec.extra_env);
            let argv = vec![
                "-p".to_string(),
                profile,
                "/bin/sh".to_string(),
                "-c".to_string(),
                spec.command.clone(),
            ];
            exec_process_group(
                "/usr/bin/sandbox-exec",
                &argv,
                &spec.cwd,
                &env,
                spec.timeout,
                cancel,
                self.backend_name(),
            )
            .await
        }
    }
}

/// Default per-stream RAM capture cap (2 MiB) protecting against OOM on noisy commands (#55).
pub const DEFAULT_MAX_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

/// Maps `spec.cwd` relative to `spec.workspace_root` into `/workspace[/rel]` (#54).
pub fn sandbox_container_cwd(spec: &SandboxExecSpec) -> String {
    let rel = spec
        .cwd
        .strip_prefix(&spec.workspace_root)
        .ok()
        .or_else(|| {
            let root_c = std::fs::canonicalize(&spec.workspace_root).ok()?;
            let cwd_c = std::fs::canonicalize(&spec.cwd).ok()?;
            cwd_c.strip_prefix(root_c).ok().map(|p| {
                // Keep relative path components safely inside `/workspace`.
                let _ = p;
                std::path::Path::new("")
            })
        });
    let rel_path = if let Ok(r) = spec.cwd.strip_prefix(&spec.workspace_root) {
        Some(r.to_path_buf())
    } else if let (Ok(root_c), Ok(cwd_c)) = (
        std::fs::canonicalize(&spec.workspace_root),
        std::fs::canonicalize(&spec.cwd),
    ) {
        cwd_c
            .strip_prefix(root_c)
            .ok()
            .map(std::path::Path::to_path_buf)
    } else {
        let _ = rel;
        None
    };

    match rel_path {
        Some(p) if !p.as_os_str().is_empty() => {
            let joined = p
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/");
            if joined.is_empty() {
                "/workspace".to_string()
            } else {
                format!("/workspace/{joined}")
            }
        }
        _ => "/workspace".to_string(),
    }
}

/// Generates hardened `bwrap` (Linux Bubblewrap) arguments with `--unshare-all`,
/// read-only system mounts (including `/lib64` & `/usr/lib64` via `--ro-bind-try` for x86_64
/// distros — #54), writable workspace bind, mapped `--chdir` (#54), and optional network sharing.
pub fn build_bubblewrap_args(spec: &SandboxExecSpec) -> Vec<String> {
    let ws = spec.workspace_root.to_string_lossy().into_owned();
    let chdir = sandbox_container_cwd(spec);
    let mut args = vec![
        "--unshare-all".to_string(),
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/usr".to_string(),
        "/usr".to_string(),
        "--ro-bind".to_string(),
        "/bin".to_string(),
        "/bin".to_string(),
        "--ro-bind".to_string(),
        "/lib".to_string(),
        "/lib".to_string(),
        "--ro-bind-try".to_string(),
        "/lib64".to_string(),
        "/lib64".to_string(),
        "--ro-bind-try".to_string(),
        "/usr/lib64".to_string(),
        "/usr/lib64".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
        "--bind".to_string(),
        ws,
        "/workspace".to_string(),
        "--chdir".to_string(),
        chdir,
    ];
    if spec.network_allowed {
        args.push("--share-net".to_string());
    }
    args.extend([
        "--".to_string(),
        "/bin/sh".to_string(),
        "-c".to_string(),
        spec.command.clone(),
    ]);
    args
}

/// Linux Bubblewrap (`bwrap`) namespace sandbox.
#[derive(Debug, Default, Clone, Copy)]
pub struct BubblewrapSandbox;

#[async_trait]
impl SandboxBackend for BubblewrapSandbox {
    fn backend_name(&self) -> &'static str {
        "bubblewrap"
    }

    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (spec, cancel);
            Err(RagoError::PolicyDenied(
                "BubblewrapSandbox is only supported on Linux".to_string(),
            ))
        }
        #[cfg(target_os = "linux")]
        {
            let env = scrubbed_env(&spec.workspace_root, &spec.extra_env);
            let argv = build_bubblewrap_args(&spec);
            exec_process_group(
                "bwrap",
                &argv,
                &spec.cwd,
                &env,
                spec.timeout,
                cancel,
                self.backend_name(),
            )
            .await
        }
    }
}

/// Fail-closed sandbox returned when no native OS sandbox (`sandbox-exec` / `bwrap`) is installed
/// on the host (S12). Callers that explicitly want unsandboxed host execution must opt in with
/// `DirectSandbox`.
#[derive(Debug, Clone)]
pub struct UnavailableSandbox {
    pub reason: String,
}

impl UnavailableSandbox {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[async_trait]
impl SandboxBackend for UnavailableSandbox {
    fn backend_name(&self) -> &'static str {
        "unavailable"
    }

    async fn exec(
        &self,
        _spec: SandboxExecSpec,
        _cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError> {
        Err(RagoError::PolicyDenied(format!(
            "OS sandbox unavailable (fail-closed): {}. Install bwrap/sandbox-exec or explicitly configure DirectSandbox for local development.",
            self.reason
        )))
    }
}

/// Selects the strongest native OS sandbox available on the current host.
/// Fails closed with `UnavailableSandbox` if neither macOS Seatbelt nor Linux Bubblewrap is present (S12).
pub fn default_os_sandbox() -> std::sync::Arc<dyn SandboxBackend> {
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").exists() {
            return std::sync::Arc::new(SeatbeltSandbox);
        }
        std::sync::Arc::new(UnavailableSandbox::new(
            "/usr/bin/sandbox-exec not found on macOS host",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/usr/bin/bwrap").exists() || Path::new("/bin/bwrap").exists() {
            return std::sync::Arc::new(BubblewrapSandbox);
        }
        std::sync::Arc::new(UnavailableSandbox::new(
            "bubblewrap (bwrap) binary not found on Linux host",
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        std::sync::Arc::new(UnavailableSandbox::new(
            "no supported native OS sandbox on this platform",
        ))
    }
}

pub(crate) async fn exec_process_group(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    cancel: CancellationToken,
    backend_name: &'static str,
) -> Result<SandboxExecOutput, RagoError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        // Place child in its own session / process group so `killpg` cleanly terminates all descendants.
        // SAFETY: `libc::setsid()` is async-signal-safe and takes no pointers.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| RagoError::ToolExecution {
        tool: "exec_command".to_string(),
        reason: format!("failed spawning sandbox process: {e}"),
    })?;

    let child_pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    // #55: Bounded streaming capture prevents OOM when a command outputs gigabytes of text.
    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_bounded_async(pipe, DEFAULT_MAX_CAPTURE_BYTES).await,
            None => String::new(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_bounded_async(pipe, DEFAULT_MAX_CAPTURE_BYTES).await,
            None => String::new(),
        }
    });

    let wait_result = tokio::select! {
        _ = cancel.cancelled() => {
            kill_process_group(child_pid);
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(RagoError::Cancelled);
        }
        _ = tokio::time::sleep(timeout) => {
            kill_process_group(child_pid);
            let _ = child.kill().await;
            let _ = child.wait().await;
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            return Ok(SandboxExecOutput {
                exit_code: -1,
                stdout,
                stderr,
                timed_out: true,
                backend: backend_name.to_string(),
            });
        }
        status = child.wait() => status,
    };

    let status = wait_result.map_err(|e| RagoError::ToolExecution {
        tool: "exec_command".to_string(),
        reason: format!("failed waiting for process: {e}"),
    })?;

    // Reap any lingering background grandchildren spawned inside the same process group.
    kill_process_group(child_pid);

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();

    Ok(SandboxExecOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout,
        stderr,
        timed_out: false,
        backend: backend_name.to_string(),
    })
}

#[cfg(unix)]
pub(crate) fn kill_process_group(pid: Option<u32>) {
    if let Some(raw_pid) = pid
        && let Ok(pgid) = i32::try_from(raw_pid)
        && pgid > 0
    {
        // SAFETY: `killpg` sends SIGKILL to the isolated process group created by `setsid`.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_process_group(_pid: Option<u32>) {}

async fn read_bounded_async<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> String {
    let mut captured = Vec::new();
    let mut scratch = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let room = max_bytes - captured.len();
                    let take = n.min(room);
                    captured.extend_from_slice(&scratch[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    let mut out = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        out.push_str("\n[output stream truncated at capture memory cap]");
    }
    out
}

fn read_bounded_sync<R: Read>(mut reader: R, max_bytes: usize) -> String {
    let mut captured = Vec::new();
    let mut scratch = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut scratch) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let room = max_bytes - captured.len();
                    let take = n.min(room);
                    captured.extend_from_slice(&scratch[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    let mut out = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        out.push_str("\n[PTY output stream truncated at capture memory cap]");
    }
    out
}

async fn exec_in_pty(
    spec: SandboxExecSpec,
    env: BTreeMap<String, String>,
    cancel: CancellationToken,
    backend_name: &'static str,
) -> Result<SandboxExecOutput, RagoError> {
    let timeout = spec.timeout;
    // #56: Share child PID + ChildKiller handle so timeout/cancellation immediately kills
    // the PTY child and its entire process group rather than leaving orphans alive!
    type PtyKillerHandle = (
        Option<u32>,
        Box<dyn portable_pty::ChildKiller + Send + Sync>,
    );
    type PtyKillerSlot = std::sync::Arc<std::sync::Mutex<Option<PtyKillerHandle>>>;

    let killer_slot: PtyKillerSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let killer_for_task = std::sync::Arc::clone(&killer_slot);

    let task = tokio::task::spawn_blocking(move || -> Result<SandboxExecOutput, RagoError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed opening PTY: {e}"),
            })?;

        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(&spec.command);
        cmd.cwd(&spec.cwd);
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed spawning PTY command: {e}"),
            })?;
        let child_pid = child.process_id();
        let killer = child.clone_killer();
        if let Ok(mut guard) = killer_for_task.lock() {
            *guard = Some((child_pid, killer));
        }
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| RagoError::ToolExecution {
                tool: "exec_command".to_string(),
                reason: format!("failed reading PTY output: {e}"),
            })?;
        drop(pair.master);

        let stdout = read_bounded_sync(reader, DEFAULT_MAX_CAPTURE_BYTES);
        let status = child.wait().map_err(|e| RagoError::ToolExecution {
            tool: "exec_command".to_string(),
            reason: format!("failed waiting on PTY child: {e}"),
        })?;
        kill_process_group(child_pid);

        Ok(SandboxExecOutput {
            exit_code: i32::try_from(status.exit_code()).unwrap_or(-1),
            stdout,
            stderr: String::new(),
            timed_out: false,
            backend: format!("{backend_name}+pty"),
        })
    });

    let terminate_pty = |slot: &PtyKillerSlot| {
        if let Ok(mut guard) = slot.lock()
            && let Some((pid, mut killer)) = guard.take()
        {
            let _ = killer.kill();
            kill_process_group(pid);
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => {
            terminate_pty(&killer_slot);
            Err(RagoError::Cancelled)
        }
        _ = tokio::time::sleep(timeout) => {
            terminate_pty(&killer_slot);
            Ok(SandboxExecOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr: "PTY command timed out".to_string(),
                timed_out: true,
                backend: format!("{backend_name}+pty"),
            })
        }
        res = task => res.map_err(|e| RagoError::Internal(format!("PTY task panicked: {e}")))?,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn scrubbed_env_blocks_secrets_and_sets_safe_defaults() {
        let dir = tempdir().unwrap();
        let mut extra = BTreeMap::new();
        extra.insert("OPENAI_API_KEY".to_string(), "sk-secret-123".to_string());
        extra.insert("DB_PASSWORD".to_string(), "hunter2".to_string());
        extra.insert("RUST_BACKTRACE".to_string(), "1".to_string());

        let env = scrubbed_env(dir.path(), &extra);
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("DB_PASSWORD"));
        assert_eq!(env.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert!(env.contains_key("PATH"));
        assert!(env.contains_key("HOME"));
    }

    #[test]
    fn bubblewrap_args_enforce_offline_unshare_when_network_disabled() {
        let dir = tempdir().unwrap();
        let spec = SandboxExecSpec {
            workspace_root: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            command: "echo hi".to_string(),
            extra_env: BTreeMap::new(),
            network_allowed: false,
            timeout: Duration::from_secs(5),
            use_pty: false,
        };
        let args = build_bubblewrap_args(&spec);
        assert!(args.contains(&"--unshare-all".to_string()));
        assert!(!args.contains(&"--share-net".to_string()));

        let mut online_spec = spec;
        online_spec.network_allowed = true;
        assert!(build_bubblewrap_args(&online_spec).contains(&"--share-net".to_string()));
    }

    #[test]
    fn seatbelt_profile_toggles_network_rule() {
        let p = Path::new("/tmp/ws");
        assert!(build_seatbelt_profile(p, false).contains("(deny network*)"));
        assert!(build_seatbelt_profile(p, true).contains("(allow network*)"));
    }
}
