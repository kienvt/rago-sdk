---
description: Rust engineering conventions, Tokio async discipline, and Cargo workspace rules for Rago SDK.
---

# Rago Rust Engineering Standards

Apply these rules whenever creating or modifying Rust crates in Rago SDK:

## 1. Crate Hygiene & Lints
- Configure `[workspace.lints.clippy]` in root `Cargo.toml` and inherit with `[lints] workspace = true` in every crate.
- Deny `unwrap_used`, `expect_used`, and `panic` in non-test library code (`#[cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]`).
- Share versions centrally via `[workspace.dependencies]` in root `Cargo.toml`; never duplicate crate versions across member crates.

## 2. Error & Diagnostic Discipline
- Define structured errors with `thiserror` in `rago-core::RagoError` and crate-local error enums that convert cleanly into `RagoError`.
- Never embed raw HTTP response bodies, provider headers, model vendor names, API keys, or PII into `Display` messages returned to callers.
- Instrument async boundaries with `tracing::instrument(skip_all, fields(...))` so secrets/prompts are never accidentally logged via `Debug`.

## 3. Async & Concurrency
- All public trait objects exposed across crates must be `Send + Sync + 'static` where needed for Tokio multi-thread runtime.
- Never hold `std::sync::Mutex` across `.await`. Prefer `tokio::sync::RwLock`/channels or narrow critical sections.
- Offload CPU-intensive tasks (ONNX inference, OCR, large regex/compression) via `tokio::task::spawn_blocking`.
- Respect `tokio_util::sync::CancellationToken` on every streaming loop and subprocess runner.

## 4. Feature Flag Isolation
- Feature flags must be strictly additive (no mutually exclusive cargo features).
- Gate optional heavy dependencies (`ort`, `bollard`, `sqlx/postgres`, `qdrant-client`, `rago-enterprise`, `rago-gov-vn`) behind explicit Cargo features and `#[cfg(feature = "...")]`.
- Always verify `standard`, `enterprise`, and `gov-vn` profile compilation after changing dependencies or feature gates.
