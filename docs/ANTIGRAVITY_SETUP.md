# Hướng dẫn Vận hành AI Agent Antigravity cho Dự án Rago SDK

Tài liệu này tổng hợp toàn bộ **Rules, Plugins, Skills, Hooks và MCP Servers** đã được cài đặt sẵn cho dự án **Rago SDK (Rust)** cùng cách sử dụng hiệu quả trong các phiên làm việc tiếp theo với **Antigravity**.

---

## 1. Tổng quan Hệ thống Tùy biến Antigravity đã Cài đặt

### A. Workspace Root Rule (Luôn hoạt động trong repo)
- **`AGENTS.md`**: Khóa cứng 4 nguyên tắc kiến trúc bất biến, tiêu chuẩn chất lượng Rust (`clippy -D warnings`, không `.unwrap()`, UTF-8 tiếng Việt an toàn, `zeroize`), và bản đồ gọi skill theo từng khối chức năng.

### B. 3 Workspace Plugins (`.agents/plugins/` — Đã kiểm định `agy plugin validate --strict` PASS)

| Plugin | Rules | Skills (Progressive Disclosure) | Hooks | Phạm vi phục vụ |
| --- | --- | --- | --- | --- |
| **`rago-rust-engineering`** | `rules/AGENTS.md` | 1. `rust-workspace-architect` (+ `check_feature_matrix.sh`)<br>2. `rust-async-provider-sdk` (+ `openai_responses_sse.md`)<br>3. `rust-proc-macro-tools` | `PreToolUse` (`pre_tool_guard.py`)<br>`PostToolUse` (`post_rust_check.py`) | M1–M6: Cargo workspace, `rago-core`, `rago-provider`, `rago-macros`, feature flags 3 Profile, tự format `rustfmt`, chặn lệnh nguy hiểm/lộ API key. |
| **`rago-security-guardian`** | `rules/AGENTS.md` | 4. `guardian-streaming-defense` (+ `red_team_catalog.md` 26 cases)<br>5. `sandbox-harness-security` (+ `sandbox_profiles.md`) | — | M2–M3 & M6: `rago-guardian`, `rago-security`, `rago-harness`, OS Sandbox (`Seatbelt`/`Bubblewrap`/`Docker`), Red-Team Suite. |
| **`rago-platform-compliance`** | `rules/AGENTS.md` | 6. `multi-agent-team-workflow`<br>7. `tui-gateway-mcp-skills`<br>8. `enterprise-gov-vn-compliance` (+ `vn_pii_patterns.md`, `compliance_matrix.md`) | — | M4–M6: `rago-team`, `rago-workflow`, `rago-knowledge`, `rago-tui`, `rago-gateway-sdk`, `rago-server`, `rago-mcp`, `rago-skills`, `rago-enterprise`, `rago-gov-vn`. |

### C. Standalone Milestone Orchestrator Skill (`.agents/skills/`)
- **`rago-milestone-driver`** (+ `scripts/verify_milestone.sh`): Điều phối Antigravity đọc `docs/DESIGN_PLAN.md` & `docs/MILESTONE_CHECKLIST.md`, kích hoạt đúng skill miền tương ứng từng Milestone (M1–M6), chạy cổng nghiệm thu và cập nhật tiến độ.

### D. MCP Servers đã Cài đặt & Bật (`agy mcp list`)
1. **`context7`** (`npx -y @upstash/context7-mcp`): Tra cứu tài liệu API mới nhất của các crate Rust (`tokio`, `axum`, `sqlx`, `ratatui`, `rmcp`, `ort`, `schemars`, `wiremock`) và OpenAI Responses API trong lúc code.
2. **`sequential-thinking`** (`npx -y @modelcontextprotocol/server-sequential-thinking`): Suy luận đa bước cho thiết kế trait/lifetime phức tạp, state machine SSE (`GuardedStream`), và kiến trúc Multi-Agent.

---

## 2. Bước chuẩn bị Rust Toolchain (Chạy 1 lần trước Milestone 1)

Kiểm tra môi trường hiện tại cho thấy máy chưa cài `rustup`/`cargo`. Chạy lệnh sau để cài đặt đầy đủ công cụ Rust:

```bash
./scripts/bootstrap_dev_env.sh
```

*(Tùy chọn sau khi cài xong Rust)* — Cài thêm MCP tra cứu trực tiếp `docs.rs`:
```bash
cargo install docsrs-mcp && agy mcp add rust-docs "$HOME/.cargo/bin/docsrs-mcp"
```

---

## 3. Các lệnh Mẫu để Điều khiển Antigravity triển khai từng Milestone

- **Bắt đầu Milestone 1 (Microkernel Core + OpenAI Responses Provider + `#[tool]`):**
  > `/goal Triển khai trọn vẹn Milestone 1 theo docs/DESIGN_PLAN.md và docs/MILESTONE_CHECKLIST.md, dùng skill rago-milestone-driver và vượt qua toàn bộ Exit Gate M1.`
- **Triển khai song song Milestone 2 (Guardian + Security + Storage):**
  > `/teamwork Triển khai Milestone 2 gồm 3 crate rago-guardian, rago-security, rago-storage và vượt qua 26 red-team test trong red_team_catalog.md.`
- **Kiểm định nhanh bất kỳ lúc nào:**
  ```bash
  # Kiểm tra plugin Antigravity
  for p in .agents/plugins/*; do agy plugin validate "$p" --strict; done

  # Kiểm tra Milestone cụ thể (m1..m6 hoặc all)
  ./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m1
  ```
