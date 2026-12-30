# Rago SDK — Milestone Execution Checklist & Verification Gates (M1–M6)

> Tài liệu theo dõi tiến độ từng task cho **Antigravity AI Agent** và đội ngũ kỹ sư. Đánh dấu `[x]` chỉ sau khi **cổng nghiệm thu (Exit Gate)** tương ứng chạy xanh 100%.
> *(Ghi chú từ sau `v0.4.0`: `apps/rago-cli` và các external gateway plugins Telegram/Zalo đã được tách sang repo **[kienvt/rago-studio](https://github.com/kienvt/rago-studio)**.)*

---

## Pre-Flight: Môi trường phát triển (Chạy 1 lần trước M1)

- [x] Cài đặt Rust toolchain (`rustup`, `rustc`, `cargo`, `clippy`, `rustfmt`): chạy `./scripts/bootstrap_dev_env.sh` *(đã cài `rustc 1.100.1`, `cargo 1.100.1`, `clippy 0.1.100`, `rustfmt 1.11.0`)*
- [x] Xác minh `rustc --version`, `cargo clippy --version`, `cargo fmt --version`
- [ ] (Khuyến nghị) Cài `cargo-nextest`, `cargo-hack` (kiểm tra feature powerset), `cargo-deny` (kiểm tra license/advisory)
- [x] Xác minh Antigravity plugins hợp lệ (`agy plugin validate .agents/plugins/<name> --strict`) và MCP servers đã sẵn sàng (`agy mcp list`)

---

## Milestone 1 (Tuần 1–2): Microkernel Core, Extension Hooks & `rago-provider`

### Tasks
- [x] **M1.1 Workspace Scaffold:** Tạo root `Cargo.toml` (`resolver = "2"`, `[workspace.dependencies]`, `[workspace.lints.clippy]` bật `unwrap_used = "deny"` cho library crates) và skeleton cho `rago-core`, `rago-provider`, `rago-agent`, `rago-macros`, `rago`.
- [x] **M1.2 `rago-core` Contracts:** Định nghĩa `RagoError`, `Message`, `ContentPart`, `ToolDefinition`, `ToolCapability`, `TaintLevel`, `RunContext`, `RunInput`, `RunOutput`, `RunEvent`, `AgentSpec`, `TeamSpec`, `WorkflowSpec`, `Model`, `EmbeddingModel`, `Tool`, `Member`, `Storage`.
- [x] **M1.3 5 Extension Hooks (`NoOp` default):** Implement `ModelRouterHook`, `RagFilterHook`, `ComplianceHook`, `AuditExporter`, `PiiDetectorPlugin` cùng 5 struct `NoOp*` zero-overhead và `HookRegistry`.
- [x] **M1.4 `rago-provider` Registry & OpenAI Responses Driver:**
  - [x] `ProviderRegistry` hỗ trợ đăng ký driver động theo Cargo feature (`openai`, `openai-compat`).
  - [x] Driver `openai`: `POST /v1/responses` non-stream + SSE streaming state machine + `POST /v1/embeddings`.
  - [x] Driver `openai-compat`: hỗ trợ vLLM/SGLang/Ollama/Azure với custom `base_url` & headers.
  - [x] Strict JSON Schema normalizer cho output của `schemars` (`additionalProperties: false`, toàn bộ properties trong `required`, optional -> nullable).
  - [x] Retry exponential backoff + jitter cho 429/5xx.
  - [x] **Error & Header Scrubber:** Mọi raw error body / provider header bị lọc sạch trước khi lọt ra `RagoError`.
- [x] **M1.5 `rago-macros` (`#[tool]`):** Proc-macro đọc doc comments & hàm async Rust, sinh struct implement `Tool` + JSON Schema (`schemars`); kèm `trybuild` tests.
- [x] **M1.6 `rago-agent` Runtime Loop:**
  - [x] `AgentFactory::from_spec` (load từ YAML/JSON).
  - [x] `run()`, `run_stream()`, `run_typed<T>()`.
  - [x] Parallel tool execution (`join_all`) + context compaction hook.
  - [x] CLI demo example đọc `configs/agent.example.yaml`, stream mượt ra terminal và gọi tool `#[tool]`.

### Exit Gate M1
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p rago-core -p rago-provider -p rago-macros -p rago-agent
```
- [x] Toàn bộ unit test với `MockModel` và integration test `wiremock` (non-stream, SSE chunk chia nhỏ bất kỳ, strict schema, error scrub) **PASS 100%**.

---

## Milestone 2 (Tuần 3–4): Guardian, Security Governance & Storage

### Tasks
- [x] **M2.1 `rago-guardian` Ingress:**
  - [x] `Normalizer`: NFKC + strip zero-width/invisible/bidi/tag chars + detect & decode Base64/Hex đáng ngờ.
  - [x] `InjectionGuard`: Rule engine đa ngôn ngữ (Anh + Việt) phát hiện jailbreak/override instructions.
  - [x] `MaskVault`: 2-way masking (email, phone, credit card Luhn, JWT/API key Shannon entropy) + `PiiDetectorPlugin` hook + `zeroize` xóa RAM khi `Drop`.
- [x] **M2.2 `rago-guardian` Egress Streaming:**
  - [x] `CanaryGuard`: sinh canary token động theo phiên và phát hiện tức thì.
  - [x] `NgramLeakGuard`: băm cửa sổ 5–7 từ (`ahash`) của system prompt, phát hiện trích xuất từng phần.
  - [x] `ModelIdentityScrubber`: `aho-corasick` O(n) rewrite/block tên base model (`OpenAI`, `GPT-*`, `ChatGPT`, internal tools/skills) thành `brand_name`.
  - [x] `GuardedStream`: bộ đệm holdback 64–128 bytes tôn trọng ranh giới UTF-8 (`is_char_boundary`), cửa sổ quét 512 bytes, `CancellationToken` hủy ngay lập tức khi block, Selective Unmask/Redact.
- [x] **M2.3 `rago-security` Governance:**
  - [x] `PolicyGate`: parse `policy.toml`, quy tắc cứng `Deny > Ask > Allow`, khớp `ToolCapability` + `globset` + args pattern, `SessionApprovalCache`.
  - [x] `TaintTracker`: tự động nâng `Allow -> Ask` khi `taint >= Untrusted` với tool có `WriteFs`/`ExecShell`/`Network`/`ExternalWrite`.
  - [x] `BudgetTracker` (turns/tokens/cost) + `CircuitBreaker` (chống tool loop vô hạn) + `AuditSink`.
- [x] **M2.4 `rago-storage` & HITL Resume:**
  - [x] `InMemoryStore` + `SqliteStore` (`sqlx`, WAL mode, auto-migration 4 nhóm bảng: `sessions/messages`, `runs/checkpoints`, `memories`, `audit_logs`).
  - [x] Tích hợp `pause/resume` vào `rago-agent`: lưu `RunCheckpoint` khi `PolicyGate` trả `Ask`, restart process mới vẫn `resume` chính xác.

### Exit Gate M2 (Bao gồm 25+ Red-Team Tests)
```bash
cargo test -p rago-guardian -p rago-security -p rago-storage
cargo test -p rago-guardian --test red_team_suite
```
- [x] **26 Red-Team Cases PASS 100%** (tổng cộng **107/107** tests toàn workspace pass, kèm 2 runnable examples `guardian_demo` và `hitl_resume_demo`).

---

## Milestone 3 (Tuần 5–6): Terminal Harness, MCP & Skills

### Tasks
- [x] **M3.1 `rago-harness` Base Toolset & Jail:**
  - [x] Tools: `read_file`, `write_file`, `edit_file`, `list_dir`/`glob`, `grep_search`, `exec_command`, `job_status`, `job_kill`.
  - [x] `WorkspaceJail`: `canonicalize` + chặn traversal `..` + chặn symlink escape ra ngoài root.
  - [x] Shell runner: `env_clear()` + allowlist env (chứng minh không rò `OPENAI_API_KEY`), `setsid`/`killpg` diệt cả cây tiến trình con, `portable-pty`, strip ANSI, truncation + spill-to-file.
  - [x] `tree-sitter-bash` AST inspector bóc tách subshell/pipe/redirect trước khi đưa vào `PolicyGate`.
- [x] **M3.2 `SandboxBackend`:**
  - [x] `DirectSandbox` (mọi OS), `SeatbeltSandbox` (macOS `sandbox-exec` — kiểm thử thực tế trên macOS), `BubblewrapSandbox` (Linux `bwrap`).
- [x] **M3.3 `rago-mcp` Client (`rmcp`):**
  - [x] Kết nối `stdio` (`transport-child-process`) + Streamable HTTP (`transport-streamable-http-client-reqwest`) + OAuth 2.0 (`auth`).
  - [x] Wrap thành `rago_core::Tool` với namespace `<server>__<tool>`, mặc định `TaintLevel::Untrusted`, supervised auto-restart cho `stdio`.
- [x] **M3.4 `rago-skills` Loader:**
  - [x] Parse `SKILL.md` (YAML frontmatter + body + `scripts/` + `references/`).
  - [x] Progressive Disclosure qua meta-tool `load_skill` & `read_skill_resource`.
  - [x] Pin version + `blake3` hash ghi vào `AuditSink`; cô lập namespace `core:*` vs `ext:*`.

### Exit Gate M3
```bash
cargo test -p rago-harness -p rago-mcp -p rago-skills
```
- [x] Integration test: Agent sửa code & chạy test trên repo tạm trong sandbox (cả `SeatbeltSandbox` thật trên macOS); test tấn công symlink escape & đọc env secret đều bị chặn; kết nối thành công mock MCP server (`rmcp 3.16`) + auto-restart khi crash; tự nạp `SKILL.md` có log `blake3` (**135/135 tests PASS toàn workspace**, kèm 2 runnable examples trong `examples/`).

---

## Milestone 4 (Tuần 7–8): Multi-Agent (`Team`, `Workflow`) & Knowledge (RAG)

### Tasks
- [x] **M4.1 `rago-team`:**
  - [x] Chung trait `Member` cho `Agent` & `Team` (test Nested Team + `max_nesting_depth`).
  - [x] 4 chế độ: `Coordinate`, `Route`, `Broadcast`, `Tasks` (DAG dependency waves).
  - [x] Handoff & Background Sub-agent.
  - [x] **Least-Privilege & Budget Inheritance:** Test chứng minh sub-agent không thể gọi capability cha không có (`allowed_capabilities` giao) và không thể tiêu quá ngân sách còn lại của cha (`BudgetTracker::derive_child`).
  - [x] Chọn `ContextMode::Isolated` vs `ContextMode::Shared`.
- [x] **M4.2 `rago-workflow`:**
  - [x] `Step` enum (`Agent`, `Team`, `Fn`, `Sequence`, `Parallel`, `Condition`, `Loop`) + typed `WorkflowState`.
  - [x] Lưu checkpoint bền vững sau từng bước vào `Storage`, test lỗi giữa chừng & resume bỏ qua bước đã xong, kèm `WorkflowFactory::from_spec`.
- [x] **M4.3 `rago-knowledge`:**
  - [x] Document loader + Structural chunker (`#` Markdown & `Chương`/`Điều` pháp quy VN) + overlap UTF-8.
  - [x] `VectorStore` trait: `InMemoryVectorStore`, `PgVectorStore` (`feature = "pgvector"` SQL pre-filter tham số hóa), `QdrantStore` (`feature = "qdrant"` trên official `qdrant-client 1.20` gRPC).
  - [x] Auto-RAG + Agentic RAG (`search_knowledge`), tích hợp bắt buộc `RagFilterHook` (pre-filter trước tìm kiếm vector).

### Exit Gate M4
```bash
cargo test -p rago-team -p rago-workflow -p rago-knowledge
```
- [x] Integration test: `Team` 3 Agent + `Workflow` (`Parallel` + `Loop`) nạp từ `TeamSpec`/`WorkflowSpec`; test kiểm chứng Least-Privilege, Budget Inheritance, và `RagFilterHook` lọc tài liệu đúng quyền (**155/155 tests PASS toàn workspace**, kèm 2 runnable examples mới trong `examples/`).

---

## Milestone 5 (Tuần 9–10): Standalone Harness (`apps/rago-cli`), `rago-gateway-sdk` & External Gateway Plugins

### Tasks
- [x] **M5.1 Standalone Agent Harness App (`apps/rago-cli` — tách hoàn toàn khỏi Pure Headless `rago` SDK):**
  - [x] `ratatui 0.30` + `crossterm 0.29` TEA event loop bất đồng bộ (`tokio::select!`) + RAII `TerminalGuard` & panic hook nhận `RunEvent` stream; gỡ sạch `ratatui`/`crossterm` (~90 crates) khỏi root SDK workspace & profile `standard`.
  - [x] Đủ **6 trục Mode độc lập** (`WorkflowMode`, `ApprovalPolicy`, `SandboxMode` + network, `ReasoningEffort`, `OutputStyle`, `EditorKeymap` Emacs/Vim) + **4 tầng Hierarchical `config.toml`** (`/config`, `/debug-config`, `/doctor`).
  - [x] **~48 Slash Commands** (9 nhóm) + custom `.rago/commands/*.toml`, `@file#L10-L45` + `/add-dir`, `!shell` sandbox, `/btw`, `/context` breakdown, `/model` registry & inline registration, `/sessions` + `/fork` + `/rewind` (`Esc Esc` rollback cả messages & file snapshot), HITL modal (`[Y]`/`[A]`/`[N]`/`[E]` Deny + Feedback), và CLI (`rago`, `rago run`, `rago doctor`, `rago debug-config`, `rago --demo-headless`).
- [x] **M5.2 `rago-gateway-sdk` & `GatewayHost`:**
  - [x] Trait `GatewayPlugin` (đúng chữ ký chuẩn trong design + `send_typing`).
  - [x] `GatewayHost`: session mapping, per-chat lock, delta coalescing/throttling, UTF-8 & Markdown-fence-aware `split_platform_message`, allowlist + rate limiter + idempotency cache, `/help`/`/new`/`/status`/`/stop`, cross-chat HITL spoofing guard & audit trail.
- [x] **M5.3 External Gateway Plugins (Standalone NGOÀI Core & NGOÀI Workspace):**
  - [x] `plugins-examples/rago-gateway-telegram` (Bot API + Inline Keyboard HITL + 4096-char split + 429 retry + `wiremock` test).
  - [x] `plugins-examples/rago-gateway-zalo` (Zalo OA v3 + SHA-256 MAC verify + button template HITL + 2000-char split + `wiremock` test).

### Exit Gate M5
```bash
./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m5
```
- [x] Xác minh `cargo tree -p rago --no-default-features --features standard` **không chứa** bất kỳ crate nào liên quan `ratatui`/`crossterm`/Telegram/Zalo/Enterprise/Gov-VN.
- [x] Demo & integration tests xanh toàn bộ cho cả `rago-gateway-sdk`, `apps/rago-cli`, `rago-gateway-telegram` và `rago-gateway-zalo` với đủ Guardian + HITL.

---

## Milestone 6 (Tuần 11–12): AI Platform Server, `rago-enterprise` & `rago-gov-vn`

### Tasks
- [x] **M6.1 `rago-server` & Production Infra:**
  - [x] `axum 0.8` REST/SSE API (`/v1/agents`, `/v1/runs`, `/v1/runs/{id}/stream`, `/v1/runs/{id}/approve`, `DELETE /v1/subjects/{id}`), multi-tenant auth, `AgentRegistry` hot-reload (`ArcSwap` + `notify`), OpenAPI (`utoipa 6`), OTLP tracing (`tracing-opentelemetry`), HMAC-verified Polyglot Gateway Webhook Bridge.
  - [x] `PostgresStore` (`sqlx 0.9`, `feature = "postgres"`) + migrations PostgreSQL (`migrations/postgres/0001_init.sql`).
  - [x] `DockerSandbox` (`feature = "docker-sandbox"`, `bollard 0.22`, read-only rootfs, `--network=none` cho Air-Gapped, cgroups CPU/RAM/PIDs, env scrub).
  - [x] `MlInjectionGuard` (`feature = "ml-guard"`, `ort 2.0.0-rc.15` `load-dynamic` + `tokenizers 1.0` trên `tokio::task::spawn_blocking`).
- [x] **M6.2 `rago-enterprise` (3 features độc lập + dual runtime toggle):**
  - [x] `enterprise-routing`: Hybrid Cloud/On-Prem `ModelRouterHook` + Air-Gapped hard lock (fail-closed).
  - [x] `enterprise-iam`: OIDC/SAML/LDAP auth + RAG Doc-ACL pre-filter (`RagFilterHook`) + Multi-level HITL + Department Quota & Chargeback Ledger.
  - [x] `enterprise-audit`: `blake3` Tamper-Evident Hash-Chain + `verify_audit_chain()` + SIEM Syslog (RFC 5424)/CEF/OTLP exporters.
- [x] **M6.3 `rago-gov-vn` (3 features độc lập + dual runtime toggle):**
  - [x] `gov-vn-compliance`: Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP — 3 mức `AiRiskTier`, tự ép HITL cho `High`, AI Watermark metadata + footer tiếng Việt, 72h Incident Alert Hook (`WebhookIncidentSink` + SLA deadline).
  - [x] `gov-vn-data-sec`: Luật ANDL 39/2026/QH16 (5 cấp + High-Water Mark động ép Cấp 3+ On-Prem) & Luật BVDLCN 91/2025/QH15 (VN PII Pack 6 loại: CCCD 12 số 63 mã tỉnh, MST mod-11, BHYT 43 tiền tố, biển số xe, STK, SĐT + Right-to-Erasure xóa sạch DB & VectorStore kèm chứng thư ẩn danh `blake3`).
  - [x] `gov-vn-docs`: OCR PDF dấu đỏ/bảng biểu `VnAdminOcrAdapter`, metadata Số hiệu/Ngày ban hành/Hiệu lực (`Effective`-only `RagFilterHook`), Strict Grounded Citation Mode (fail-closed từ chối khi thiếu căn cứ nội bộ), và `VNeIdIdentityHook`.

### Exit Gate M6 (Kiểm định Toàn diện 3 Profile)
```bash
# Kiểm định ma trận biên dịch 3 Profile
.agents/plugins/rago-rust-engineering/skills/rust-workspace-architect/scripts/check_feature_matrix.sh

# Xác minh profile standard KHÔNG chứa rago-enterprise, rago-gov-vn, rago-server, bollard, ort hay TUI
cargo tree -p rago --no-default-features --features standard | grep -Eq "(^|[[:space:]])(ratatui|crossterm|rago-enterprise|rago-gov-vn|rago-server|bollard|ort|ort-sys) v" && exit 1 || echo "OK: standard clean"

# Full milestone verification
./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m6
```
- [x] Cả 3 profile (`standard`, `enterprise`, `gov-vn`) và toàn bộ 6 feature lẻ build xanh, `clippy --all-features -- -D warnings` sạch 0 cảnh báo.
- [x] **224 / 224 tests PASS** toàn dự án (0 failed, 1 live-Postgres test `#[ignore]`) cùng ví dụ `m6_enterprise_gov_demo`: Air-Gapped chặn outbound internet; `verify_audit_chain()` phát hiện 100% hành vi sửa/xóa 1 byte log; High-Water Mark tự động nâng cấp dữ liệu hỗn hợp và ép route On-Prem; VN PII Pack mask & unmask chính xác trên SSE; Right-to-Erasure xóa sạch dấu vết trên cả DB & VectorStore; Strict Grounded từ chối câu hỏi ngoài nguồn tài liệu.
