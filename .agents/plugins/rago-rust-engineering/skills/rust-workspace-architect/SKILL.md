---
name: rust-workspace-architect
description: >-
  Use when scaffolding or modifying the Rago SDK Cargo workspace, adding new
  crates, managing workspace dependencies and lints, wiring Cargo feature flags
  for Standard/Enterprise/Gov-VN profiles, or verifying acyclic crate boundaries.
---

# Rust Workspace Architect (Rago SDK)

Follow this procedure when setting up or modifying the Cargo workspace, crate boundaries, or feature-flag profiles.

## 1. Workspace Root Structure
1. Use `resolver = "2"` in root `Cargo.toml`.
2. Centralize all crate versions in `[workspace.dependencies]` and lint settings in `[workspace.lints.clippy]`.
3. Every member crate under `crates/` inherits `[lints] workspace = true`.
4. Keep external example gateway plugins (`plugins-examples/rago-gateway-*`) **excluded** from the core workspace default build or strictly depending only on `rago-gateway-sdk` so Core never pulls chat-platform dependencies.

## 2. Acyclic Dependency Rules
- `rago-core` has **zero** internal workspace dependencies.
- `rago-enterprise` and `rago-gov-vn` are optional crates wired only in `crates/rago` (facade) and `crates/rago-server` via feature flags.
- Core (`rago-core`, `rago-agent`, `rago-team`, `rago-workflow`) must NEVER depend on `rago-enterprise`, `rago-gov-vn`, `rago-tui`, or any chat SDK.

## 3. Feature Profile Definitions (in `crates/rago/Cargo.toml`)
- `standard`: `provider-openai`, `guardian`, `security`, `harness`, `mcp`, `skills`, `sqlite`, `tui`.
- `enterprise`: `standard`, `provider-openai-compat`, `server`, `postgres`, `enterprise-routing`, `enterprise-iam`, `enterprise-audit`.
- `gov-vn`: `enterprise`, `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs`, `docker-sandbox`, `ml-guard`.

## 4. Verification
After any `Cargo.toml` or feature-gate change, run the verification script:
- [check_feature_matrix.sh](./scripts/check_feature_matrix.sh)

Verify explicitly that `standard` contains zero Enterprise/Gov-VN symbols:
```bash
cargo tree -p rago --no-default-features --features standard | grep -E "rago-enterprise|rago-gov-vn" && exit 1 || echo "OK"
```
