# Rago CLI & Coding-Agent Harness — Hướng dẫn Toàn tập (`apps/rago-cli`)

**`rago`** là ứng dụng Coding-Agent CLI & TUI độc lập (`apps/rago-cli`) được xây dựng trên Pure Headless `rago` SDK, hỗ trợ đầy đủ **LLM thật** (OpenAI, Ollama, LM Studio, OpenRouter, DeepSeek, vLLM/SGLang On-Prem), **8 công cụ thao tác mã nguồn thật trong OS Sandbox**, **50 slash commands**, **6 trục mode độc lập**, và quy trình onboarding an toàn gồm **Provider Setup Wizard**, **Workspace Trust Gate**, và **Project Init Wizard**.

---

## 1. Cài đặt & Khởi chạy Nhanh

```bash
# Cài lệnh `rago` vào ~/.cargo/bin (dùng được ở mọi thư mục dự án)
cargo install --path apps/rago-cli

# Hoặc build bản release tại chỗ:
cargo build --manifest-path apps/rago-cli/Cargo.toml --release
./apps/rago-cli/target/release/rago --help
```

### Các lệnh CLI chính
| Lệnh | Mô tả |
| --- | --- |
| `rago` | Mở TUI tương tác (lần đầu tự mở **Provider Setup Wizard** nếu chưa có LLM, sau đó hỏi **Workspace Trust**) |
| `rago setup` | Mở lại màn hình **Provider Setup Wizard** bất kỳ lúc nào |
| `rago init` | Mở màn hình **Project Init Wizard** (nhận diện stack & tạo `AGENTS.md`, `.rago/config.toml`, custom command) |
| `rago init --yes` | Khởi tạo nhanh dự án không cần giao diện tương tác (tự nhận diện Rust/Node/Python/Go) |
| `rago run "<prompt>"` | Chạy 1 lượt headless streaming ra stdout (có hỗ trợ gọi tool & duyệt HITL `[y/a/n]`) |
| `rago doctor` | Kiểm tra sức khỏe môi trường: API keys, OS Sandbox, thư mục cấu hình, Git |
| `rago debug-config` | In toàn bộ cấu hình hiện hành kèm nguồn gốc 4 tầng (provenance) |
| `rago --demo-headless` | Render 5 khung hình TUI mẫu (HITL, `/config`, `/model`, `/setup`, `/init`) không cần API key |
| `rago --mock` | Mở TUI chế độ offline MockModel để trải nghiệm lệnh/phím tắt |

---

## 2. Quy trình Onboarding (3 Màn hình Tương tác)

### 2.1 Màn hình 1: Provider Setup Wizard (`rago setup` hoặc `/setup`)
Khi chạy `rago` lần đầu tiên (chưa có `OPENAI_API_KEY`, `RAGO_BASE_URL`, hay `~/.rago/config.toml`), TUI sẽ tự động mở **Provider Setup Wizard**:

1. **Bước 1/2 — Chọn Provider Preset (`↑/↓` + `Enter`, hoặc `S` bỏ qua dùng Mock):**
   - `OpenAI (Responses API)` — `gpt-4o-mini` / `gpt-5-mini` / `gpt-5` (`OPENAI_API_KEY`)
   - `Ollama (Local — Free, No API Key)` — `qwen2.5-coder:14b` (`http://localhost:11434/v1`)
   - `LM Studio (Local — No API Key)` — `qwen2.5-coder-7b-instruct` (`http://localhost:1234/v1`)
   - `OpenRouter (Multi-Model Gateway)` — `anthropic/claude-sonnet-4` (`https://openrouter.ai/api/v1`, `OPENROUTER_API_KEY`)
   - `DeepSeek API` — `deepseek-chat` (`https://api.deepseek.com/v1`, `DEEPSEEK_API_KEY`)
   - `vLLM / SGLang / On-Prem Custom` — `Qwen/Qwen2.5-72B-Instruct` (`http://127.0.0.1:8000/v1`, tùy chọn `VLLM_API_KEY`)

2. **Bước 2/2 — Cấu hình & Kết nối Trực tiếp (`↑/↓`/`Tab` di chuyển, `Space`/`←`/`→` đổi lựa chọn):**
   - `Model ID`, `Base URL`, `API Key Env Var`
   - `API Key (masked)`: hiển thị dạng `•••••`. **Nguyên tắc bảo mật:** raw API key **KHÔNG BAO GIỜ** được ghi vào `config.toml`; bạn có thể chọn:
     - `[x] Save privately to ~/.rago/.env (chmod 600)` — lưu tách biệt tại `~/.rago/.env` với quyền chỉ chủ sở hữu đọc được, tự động nạp ở các phiên sau.
     - `[ ] Session memory only` — chỉ giữ trong RAM phiên hiện tại.
   - `Config Save Scope`: `Global (~/.rago/config.toml)` hoặc `Project Local (.rago/config.local.toml)`.
   - `Approval Policy`: `on-request` / `auto-edit` / `dont-ask` / `never`.
   - Nhấn **`Ctrl+T`** để **Test kết nối & kiểm tra credentials** ngay tại màn hình.
   - Nhấn **`Enter`** (hoặc `Ctrl+S`) để **lưu cấu hình và chuyển thẳng sang LLM thật ngay lập tức không cần khởi động lại CLI**!

### 2.2 Màn hình 2: Workspace Trust Gate (An toàn khi mở Repo mới)
Lần đầu tiên bạn mở `rago` trong một thư mục dự án mới, màn hình **Workspace Trust Gate** hiện lên:
- **`[Y / Enter]`**: Tin cậy workspace (bật `workspace-write` trong `WorkspaceJail` + OS Sandbox và ghi nhớ vào `~/.rago/trusted_workspaces.toml` để lần sau không hỏi lại).
- **`[R / Esc]`**: Mở ở **Read-Only Safe Mode** (chỉ đọc & phân tích mã nguồn, khóa cứng mọi thao tác ghi file và chạy shell).
- **`[N / Q]`**: Thoát an toàn.
*(Với CI/script tự động, có thể truyền cờ `--trust`.)*

### 2.3 Màn hình 3: Project Init Wizard (`rago init` hoặc `/init --wizard`)
Tự động nhận diện công nghệ của repo (`Rust (Cargo)`, `Node.js / TypeScript`, `Python`, `Go`, `Generic`) và cho phép bật/tắt (`Space`) rồi nhấn `Enter` để khởi tạo (an toàn idempotent — **không bao giờ ghi đè** file đã có):
- `[x] AGENTS.md` — quy ước dự án kèm lệnh format/lint/test phù hợp với ngôn ngữ vừa nhận diện (được `rago` tự động nạp vào system prompt!).
- `[x] .rago/config.toml` — cấu hình chia sẻ cho cả team (an toàn commit git).
- `[x] .rago/commands/quick-review.toml` — custom slash command mẫu (`/quick-review`).
- `[x] .gitignore` — tự động thêm `.rago/config.local.toml`, `.rago/rago.db`, `.rago/.env`.

---

## 3. Công thức Kết nối LLM qua Cờ dòng lệnh (CLI Flags)

Bạn có thể ghi đè provider/model bất kỳ lúc nào mà không cần sửa `config.toml`:

```bash
# 1. OpenAI (Responses API /v1/responses)
export OPENAI_API_KEY="sk-..."
rago --model gpt-4o-mini

# 2. Ollama local (miễn phí, chạy riêng tư 100%)
rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b

# 3. LM Studio local
rago --provider openai-compat --base-url http://localhost:1234/v1 --model qwen2.5-coder-7b-instruct

# 4. OpenRouter (Claude / Gemini / GPT / Qwen)
export OPENROUTER_API_KEY="sk-or-..."
rago --provider openai-compat \
     --base-url https://openrouter.ai/api/v1 \
     --api-key-env OPENROUTER_API_KEY \
     --model anthropic/claude-sonnet-4

# 5. DeepSeek
export DEEPSEEK_API_KEY="sk-..."
rago --provider openai-compat \
     --base-url https://api.deepseek.com/v1 \
     --api-key-env DEEPSEEK_API_KEY \
     --model deepseek-chat

# 6. vLLM / SGLang On-Prem / Air-Gapped
rago --provider openai-compat \
     --base-url https://vllm.internal.gov.vn/v1 \
     --model Qwen/Qwen2.5-72B-Instruct
```

---

## 4. 6 Trục Mode Độc lập & Chính sách Bảo mật

Mọi trục có thể điều chỉnh độc lập qua phím tắt, slash command, hoặc modal `/config`:

| Trục Mode | Giá trị | Cách chuyển nhanh | Ý nghĩa |
| --- | --- | --- | --- |
| **1. Workflow Mode** | `Build` · `Plan` · `Review` · `Ask` | `Shift+Tab` hoặc `/plan`, `/mode` | `Plan`/`Review`/`Ask` tự động khóa chỉ đọc (`ReadFs` only) |
| **2. Approval Policy** | `on-request` · `auto-edit` · `dont-ask` · `never` | `/permissions` | `on-request` hỏi duyệt trước khi ghi file/chạy shell; `auto-edit` tự duyệt sửa file và chỉ hỏi shell; `dont-ask` tự từ chối mọi yêu cầu duyệt |
| **3. Sandbox Mode** | `read-only` · `workspace-write` · `full-access` (+ `net=on/off`) | `/sandbox` | Kết hợp `WorkspaceJail` + `SeatbeltSandbox` (macOS) / `BubblewrapSandbox` (Linux) |
| **4. Reasoning Effort** | `low` · `medium` · `high` · `max` | `/effort` | Mức độ suy luận của model |
| **5. Output Style** | `concise` · `standard` · `explanatory` · `patch-only` | `/output-style` | Định dạng câu trả lời tiết kiệm token |
| **6. Editor Keymap** | `Emacs` · `Vim` (Normal/Insert) | `/vim` hoặc `/keymap` | Kiểu soạn thảo trong ô nhập liệu |

### HITL Approval Modal (Duyệt hành động nguy hiểm)
Khi Agent gọi `write_file`, `edit_file`, hoặc `exec_command` cần duyệt, modal hiển thị rõ tool + diff preview + cảnh báo Taint:
- **`[Y]`** — **Allow Once**: cho phép thực thi đúng 1 lệnh này.
- **`[A]`** — **Allow Session**: cho phép cùng nhóm hành động trong phiên hiện tại (`SessionApprovalCache`).
- **`[N]`** — **Deny**: từ chối, trả kết quả từ chối cho Agent.
- **`[E]`** — **Deny + Feedback**: nhập lời góp ý (vd: *"Đừng sửa Cargo.toml, chỉ sửa trong src/"*) → Agent nhận ngay phản hồi và đề xuất phương án mới!

---

## 5. Bảng 50 Slash Commands & Cú pháp Đặc biệt

### Cú pháp đặc biệt trong ô nhập liệu
- **`@path/to/file.rs#L10-L45`**: đính kèm **chính xác từ dòng 10 đến 45** (tiết kiệm 70–90% token so với đọc cả file, tự kiểm tra `WorkspaceJail` chống path traversal).
- **`!git status`** (hoặc `!cargo test -p rago-core`): chạy lệnh shell trực tiếp trong OS Sandbox mà không tốn token gọi LLM.
- **`/btw <câu hỏi phụ>`**: hỏi nhanh 1 câu độc lập không làm phình lịch sử hội thoại chính.

### Danh mục đầy đủ 50 Built-in Commands
| Nhóm | Các lệnh |
| --- | --- |
| **1. Session & Rewind** | `/new`, `/clear`, `/sessions`, `/resume`, `/fork`, `/rewind` (`Esc Esc`), `/undo`, `/export`, `/quit` (`/exit`) |
| **2. Context & Token** | `/context`, `/compact`, `/cost`, `/usage`, `/btw`, `/add-dir`, `/mention` |
| **3. Model & Setup** | `/setup` (`/onboard`), `/model`, `/model add`, `/connect`, `/effort`, `/output-style` |
| **4. Security & Sandbox** | `/permissions` (`/approvals`), `/sandbox`, `/guardian` |
| **5. Config & UI** | `/config` (`/settings`), `/debug-config`, `/doctor`, `/status`, `/statusline`, `/theme`, `/vim`, `/keymap`, `/details` |
| **6. Workflow & Project** | `/plan`, `/mode`, `/diff`, `/review`, `/security-review`, `/todos`, `/init`, `/init --wizard`, `/memory` |
| **7. Ecosystem** | `/agents`, `/tools`, `/collab`, `/mcp`, `/skills`, `/hooks` |
| **8. Shell & Help** | `/ps`, `/editor`, `/help` |

### Tạo Custom Slash Command cho Dự án (`.rago/commands/*.toml`)
Đặt file `.rago/commands/bench.toml` trong repo của bạn:
```toml
name = "bench"
description = "Chạy kiểm tra hiệu năng và gợi ý tối ưu hóa"
prompt = "Kiểm tra các điểm nóng cấp phát bộ nhớ và đề xuất bản vá tối ưu kèm benchmark."
```
Ngay lập tức lệnh `/bench` sẽ xuất hiện trong Slash Palette!

---

## 6. Phím tắt Chính

| Phím tắt | Tác dụng |
| --- | --- |
| `Shift+Tab` | Xoay vòng Workflow Mode (`BUILD → PLAN → REVIEW → ASK`) |
| `Tab` | Đổi vùng focus (`Input → Inspector → Conversation → DiffViewer`) |
| `Esc Esc` | Mở **Rewind Modal** quay ngược hội thoại & khôi phục file snapshot trên đĩa |
| `Ctrl+C` | Hủy lượt đang stream (khi đang chạy) hoặc thoát sạch khôi phục terminal |
| `↑ / ↓` | Điều hướng trong popup `/`, `@file`, hoặc các Modal |
| `PgUp / PgDn` / Cuộn chuột | Cuộn khung hội thoại hoặc Diff Viewer |
| `i / Esc / h j k l / x / 0 / $` | Các phím cơ bản khi bật chế độ `/vim` |

---

## 7. Xử lý Sự cố Thường gặp

1. **`rago` tự mở Offline Mock Mode thay vì gọi LLM thật:**
   - Chạy `rago doctor` để xem biến môi trường API key hoặc `base_url` nào đang thiếu.
   - Hoặc gõ `/setup` ngay trong TUI, chọn preset (vd: OpenAI hoặc Ollama), nhấn **`Ctrl+T`** để kiểm tra kết nối, rồi nhấn **`Enter`** để chuyển sang live LLM ngay lập tức.
2. **Lỗi không kết nối được Ollama / LM Studio:**
   - Kiểm tra Ollama đang chạy (`ollama serve` & `ollama list`), cổng mặc định `http://localhost:11434/v1` (Rago tự xử lý đúng cả có lẫn không có hậu tố `/v1`).
3. **Lệnh `!shell` bị chặn:**
   - Bạn đang ở `PLAN`/`REVIEW`/`ASK` hoặc `SandboxMode::ReadOnly`. Nhấn `Shift+Tab` về `BUILD` hoặc gõ `/sandbox workspace-write`.
4. **Muốn biết một cấu hình đang lấy từ file hay env nào:**
   - Gõ `/debug-config` hoặc chạy `rago debug-config` để xem bảng nguồn gốc 4 tầng chi tiết.
