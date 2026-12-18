# OS Sandbox Backend Reference (`rago-harness`)

## `SandboxBackend` Trait Contract
```rust
#[async_trait]
pub trait SandboxBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;
    async fn exec(
        &self,
        spec: SandboxExecSpec,
        cancel: CancellationToken,
    ) -> Result<SandboxExecOutput, RagoError>;
}
```
Where `SandboxExecSpec` includes: `workspace_root`, `cwd`, `argv`, `env_allowlist`, `network_allowed: bool`, `timeout`, `max_output_bytes`, `use_pty: bool`.

## 1. `DirectSandbox` (Cross-platform fallback / unit tests)
- Enforces `WorkspaceJail`, `env_clear()` allowlist, `setsid`/`killpg`, timeout, and output truncation.
- Reports `sandbox_level = "direct"` in status bar & audit logs so operators know OS-level isolation is not active.

## 2. `SeatbeltSandbox` (macOS — `#[cfg(target_os = "macos")]`)
- Executes via `/usr/bin/sandbox-exec -f <generated_profile.sb> -- <cmd>`.
- Profile rules:
  - `(version 1)`
  - `(deny default)`
  - Allow read-only system libs/binaries (`/usr/lib`, `/System/Library`, `/bin`, `/usr/bin`, `/opt/homebrew` as needed).
  - Allow read/write ONLY inside `(subpath "<canonical_workspace_root>")` and session temp dir.
  - `(deny network*)` unless `spec.network_allowed == true`.
  - `(allow process-exec)` & `(allow process-fork)` constrained to allowed paths.

## 3. `BubblewrapSandbox` (Linux — `#[cfg(target_os = "linux")]`)
- Executes via `bwrap` with isolated namespaces:
  - `--unshare-all` (drop `--share-net` when `network_allowed == false` — strict Air-Gapped isolation).
  - `--ro-bind /usr /usr`, `--ro-bind /lib /lib`, `--ro-bind /bin /bin`.
  - `--bind <canonical_workspace_root> /workspace`, `--chdir /workspace`.
  - `--proc /proc --dev /dev --tmpfs /tmp --die-with-parent`.
- Optionally layer `landlock` crate rules for defense-in-depth when `bwrap` is unavailable.

## 4. `DockerSandbox` (`feature = "docker-sandbox"`, production & Gov-VN)
- Uses `bollard` or Docker CLI against local daemon.
- Hardening flags:
  - `--read-only` root filesystem + `--tmpfs /tmp:rw,noexec,nosuid,size=256m`
  - `--cap-drop=ALL`, `--security-opt=no-new-privileges:true`
  - `--network=none` whenever `network_allowed == false` or `air_gapped_only == true`
  - `--memory`, `--cpus`, `--pids-limit` enforced from tenant/agent policy
  - Mount workspace strictly at `/workspace:rw` (or `:ro` for read-only agents).
