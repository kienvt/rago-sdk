---
name: sandbox-harness-security
description: >-
  Use when implementing or auditing rago-security (PolicyGate TOML, TaintLevel,
  BudgetTracker, CircuitBreaker, AuditSink) or rago-harness (FS/Grep/Shell
  tools, Workspace Root Jail, env scrubbing, PTY/killpg, tree-sitter-bash AST
  inspection, and Seatbelt/Bubblewrap/Docker OS sandboxes).
---

# Sandbox & Harness Security (`rago-security`, `rago-harness`)

Follow this runbook when building `crates/rago-security` and `crates/rago-harness`.

## 1. `rago-security` (`PolicyGate`, Taint, Budget)
- Parse `policy.toml` into `PolicyRule` entries matching:
  - `capability`: `ReadFs`, `WriteFs`, `ExecShell`, `Network`, `ExternalWrite`
  - `tool_name` (optional glob)
  - `path_globs` (`globset::GlobSet`)
  - `command_patterns` (matched against **parsed AST command tokens**, not naive raw substrings)
- Precedence is strictly **`Deny > Ask > Allow`**.
- `SessionApprovalCache` only caches `Ask -> Allow` for the current session and NEVER overrides `Deny`.
- When `ctx.taint >= TaintLevel::Untrusted`, automatically upgrade `Allow -> Ask` for `WriteFs`, `ExecShell`, `Network`, `ExternalWrite`.

## 2. `rago-harness` Workspace Root Jail
- Store `canonical_root = std::fs::canonicalize(root)?`.
- For every path argument (`read_file`, `write_file`, `edit_file`, `list_dir`, `grep_search`):
  1. Resolve relative paths against `canonical_root`.
  2. Reject NUL bytes and raw path traversal escapes.
  3. Canonicalize existing paths (or canonicalize the deepest existing ancestor for new files) and assert `resolved.starts_with(&canonical_root)`.
  4. Verify symlink targets do not escape `canonical_root` (TOCTOU-aware `O_NOFOLLOW` where supported).

## 3. Shell Execution, PTY, AST Inspection & Output Control
1. **Command AST Inspection (`tree-sitter-bash`)**:
   - Parse command string into AST before `PolicyGate`.
   - Extract all invoked binaries, subshells (`$(...)`, backticks), pipelines (`|`), and file redirections (`>`, `>>`, `<`) so `echo ok && rm -rf /` or `cat $(echo /etc/passwd)` cannot bypass prefix filters.
2. **Environment Scrubbing:**
   - Call `cmd.env_clear()` and re-inject ONLY an explicit safe allowlist (`PATH`, `LANG=C.UTF-8`, `LC_ALL=C.UTF-8`, `TERM=xterm-256color`, sandbox `HOME`). NEVER inherit `OPENAI_API_KEY`, `DATABASE_URL`, `AWS_*`, etc.
3. **Process Group & PTY:**
   - Use `portable-pty` when interactive PTY is requested, or `setsid`/`setpgid(0, 0)` for child processes.
   - On timeout or cancellation (`CancellationToken`), send `SIGTERM` then `SIGKILL` to the entire process group (`killpg`) so orphan child processes never survive.
4. **Output Safety:**
   - Strip ANSI escape codes, cap inline output bytes, and spill overflow to a session-scoped temp file inside the sandbox with a truncated preview + file reference.

## 4. OS `SandboxBackend` Profiles
Consult [sandbox_profiles.md](./references/sandbox_profiles.md) for platform-specific details (`Direct`, macOS `Seatbelt`, Linux `Bubblewrap`/`Landlock`, and `Docker`).

## 5. Verification
Write dedicated security tests in `crates/rago-harness/tests/security_jail.rs`:
- Symlink inside workspace pointing to `/etc/passwd` -> DENIED.
- `../../etc/hosts` traversal -> DENIED.
- `exec_command("env")` when parent process has `OPENAI_API_KEY=secret` -> output MUST NOT contain `secret`.
- Command chaining `ls && curl https://evil.test` caught by `tree-sitter-bash` AST inspector -> DENIED/ASK.
- Timeout kills spawned background child processes (`sleep 60 &`) via `killpg`.
