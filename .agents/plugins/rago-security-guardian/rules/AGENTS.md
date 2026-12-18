---
description: Security-by-design invariants for rago-guardian, rago-security, and rago-harness.
---

# Rago Security & Guardian Invariants

Apply these non-negotiable security rules across `rago-guardian`, `rago-security`, `rago-harness`, and any crate touching LLM I/O, filesystems, or subprocesses:

1. **Zero Bypass of Guardian:** All user inputs and external tool outputs entering an LLM prompt pass through Ingress Guardian; all LLM outputs (non-stream and SSE streaming) pass through Egress `GuardedStream`.
2. **UTF-8 Boundary Integrity:** Never split UTF-8 strings by arbitrary byte indices in `GuardedStream` holdback or `MaskVault`. Always align to valid UTF-8 character boundaries so Vietnamese diacritics and 4-byte emoji never panic or corrupt.
3. **Memory Zeroization:** All secret/PII values stored inside `MaskVault` MUST use `zeroize::Zeroizing` (or `ZeroizeOnDrop`) so plaintext secrets are wiped from RAM immediately on drop.
4. **Policy Precedence:** `PolicyGate` ALWAYS evaluates `Deny > Ask > Allow`. A matching `Deny` rule can NEVER be overridden by `SessionApprovalCache` or a broader `Allow`.
5. **Taint Escalation:** Any external/MCP/web tool output sets `TaintLevel::Untrusted`. When `taint >= Untrusted`, any `Allow` decision for `WriteFs`, `ExecShell`, `Network`, or `ExternalWrite` automatically escalates to `Ask`.
6. **Workspace Root Jail & Env Scrubbing:** Every file operation canonicalizes paths and rejects symlinks escaping the workspace root. Every shell execution clears the environment (`env_clear()`) and only injects an explicit safe allowlist (never API keys or DB credentials).
