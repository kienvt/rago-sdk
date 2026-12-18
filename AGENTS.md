---
description: Rago SDK (Rust) workspace architecture invariants, crate boundary rules, and engineering quality gates.
---

# Rago SDK — Workspace Rules (`AGENTS.md`)

You are building **Rago SDK**, a Rust AI Agent & Multi-Agent SDK designed for both lightweight CLI/TUI/commercial AI platforms and Enterprise / Vietnam Government (Gov-VN) compliance deployments.

**Source of Truth Documents:**
- Architecture source: `rago_sdk_architecture_design.md`
- Detailed technical plan: `docs/DESIGN_PLAN.md`
- Milestone execution checklist: `docs/MILESTONE_CHECKLIST.md`

---

## 1. Four Immutable Architectural Invariants

Never violate these four rules in any crate, PR, or refactor:

1. **Microkernel + Zero-Overhead Extension Hooks:**
   - `rago-core` must stay minimal and depend on NO other workspace crate.
   - All Enterprise (`rago-enterprise`) and Gov-VN (`rago-gov-vn`) capabilities plug into `rago-core` strictly via the 5 `NoOp`-default Hook Traits (`ModelRouterHook`, `RagFilterHook`, `ComplianceHook`, `AuditExporter`, `PiiDetectorPlugin`) and Cargo feature flags + runtime toggles (`platform.toml` / `AgentSpec`).
   - Compiling the `standard` profile MUST NEVER link code from `rago-enterprise` or `rago-gov-vn`.
2. **Transport-Agnostic Core & Decoupled Gateway Plugins:**
   - Core crates (`rago-core`, `rago-agent`, `rago-team`, `rago-workflow`) MUST NEVER depend on Telegram, Zalo, Teams, Slack, or any chat platform crate.
   - All chat/messaging integrations live outside Core and implement `rago_gateway_sdk::GatewayPlugin` or connect over `rago-server`'s Webhook/gRPC bridge.
3. **Security & Guardian by Design:**
   - Every LLM ingress and egress (including SSE streaming) passes through `rago-guardian`.
   - Every tool, filesystem, shell, and MCP call passes through `rago-security` (`PolicyGate`, `TaintLevel`, `BudgetTracker`, `CircuitBreaker`, HITL checkpoint) and `rago-harness` OS Sandbox.
   - Never leak raw upstream LLM provider errors, provider headers, model names, API keys, or unmasked PII/secrets in logs, tool outputs, or errors.
4. **Provider-Agnostic, OpenAI-First, Sovereign-Ready:**
   - `rago-provider` defaults to `openai` (OpenAI Responses API `/v1/responses` + `/v1/embeddings`) while cleanly supporting `openai-compat` (vLLM, SGLang, Ollama, LiteLLM, Azure) and custom drivers for Hybrid Cloud/On-Prem and 100% Air-Gapped operation.

---

## 2. Rust Engineering Quality Gates

- **Error Handling:** Library crates use `thiserror` (`RagoError`); never use `.unwrap()`, `.expect()`, or `panic!()` in non-test library code.
- **UTF-8 Safety:** Vietnamese text (2–3 byte UTF-8) and emoji (4-byte UTF-8) are first-class citizens. Never slice `&str` by raw byte index without verifying `is_char_boundary` or using `floor_char_boundary`.
- **Memory Hygiene:** Sensitive data in `MaskVault`, credentials, and tokens MUST be wrapped in `zeroize::Zeroizing` (or derive `ZeroizeOnDrop`).
- **Async Discipline:** Never block Tokio worker threads with synchronous I/O, heavy CPU work (e.g., ONNX inference, OCR, large regex/crypto), or `std::sync::Mutex` held across `.await`. Use `tokio::task::spawn_blocking` when appropriate.
- **Pre-Completion Verification:** Before marking any milestone task complete, run:
  1. `cargo fmt --all --check`
  2. `cargo clippy --workspace --all-targets -- -D warnings`
  3. Relevant `cargo test` suites (including `wiremock` / red-team tests when applicable)
  4. Feature-flag profile checks when modifying `Cargo.toml` or feature-gated modules.

---

## 3. Available Project Skills & MCP Tools

Activate the relevant skill before implementing a subsystem:
- `rago-milestone-driver`: Orchestrating M1–M6 execution and exit gates.
- `rust-workspace-architect`: Workspace Cargo setup, crate DAG, and 3-profile feature matrix checks.
- `rust-async-provider-sdk`: `rago-provider`, OpenAI `/v1/responses` SSE, strict `schemars`, `wiremock`.
- `rust-proc-macro-tools`: `rago-macros` (`#[tool]`) and `trybuild` tests.
- `guardian-streaming-defense`: `rago-guardian` (`GuardedStream`, Canary, N-gram, `MaskVault`, ONNX, 25+ red-team tests).
- `sandbox-harness-security`: `rago-security` (`PolicyGate`, Taint, Budget) and `rago-harness` (Workspace Jail, PTY, `tree-sitter-bash`, Seatbelt/Bubblewrap/Docker).
- `multi-agent-team-workflow`: `rago-agent`, `rago-team`, `rago-workflow`, `rago-knowledge`.
- `tui-gateway-mcp-skills`: `rago-tui`, `rago-gateway-sdk`, `rago-server`, `rago-mcp` (`rmcp`), `rago-skills`.
- `enterprise-gov-vn-compliance`: `rago-enterprise` and `rago-gov-vn` (Luật AI 134/2025, Luật ANDL 39/2026, Luật BVDLCN 91/2025, VN Admin Docs).

Use `context7` MCP to verify current crate APIs (`rmcp`, `ratatui`, `axum`, `sqlx`, `ort`, `schemars`, `wiremock`, `tokio`) before writing integration code, and `sequential-thinking` MCP for complex state-machine or trait/lifetime design.
