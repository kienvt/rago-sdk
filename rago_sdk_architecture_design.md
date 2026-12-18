# Tài liệu Thiết kế Kiến trúc & Kế hoạch Triển khai: Rago SDK (Rust)

## 1. Tầm nhìn, Phạm vi & Nguyên tắc Kiến trúc

**Rago** là một SDK xây dựng hệ thống **AI Agent & Multi-Agent** viết bằng **Rust**, định hướng từ đầu cho cả môi trường phát triển linh hoạt (CLI/TUI, AI Platform thương mại) lẫn các yêu cầu khắt khe của **Doanh nghiệp lớn (Enterprise) và Cơ quan Chính phủ tại Việt Nam**.

### 4 Nguyên tắc kiến trúc bất biến

1. **Microkernel + Extension Hooks (Zero-Overhead Toggle):** Phần lõi (`Core`) siêu gọn, chỉ cung cấp vòng lặp thực thi và các **Hook Trait** với bản cài đặt mặc định `NoOp`. Toàn bộ tính năng Enterprise và Chính phủ VN được module hóa thành các gói tùy chọn, bật/tắt được ở cả **Compile-time** (Cargo feature flags) lẫn **Runtime** (`platform.toml` / `AgentSpec`).
2. **Transport-Agnostic & Gateway Plugin:** Core tuyệt đối không phụ thuộc Telegram, Zalo hay bất kỳ nền tảng chat nào. Core chỉ định nghĩa hợp đồng `rago-gateway-sdk`; mọi kênh giao tiếp đều là plugin bên ngoài (Rust crate rời hoặc Webhook/gRPC bridge).
3. **Security & Guardian by Design:** Mọi dữ liệu vào/ra LLM đều đi qua `rago-guardian` (kể cả trên SSE streaming); mọi hành động ra hệ thống đều qua `rago-security` (`PolicyGate`, Taint Tracking, HITL Checkpoint) và OS Sandbox.
4. **Provider-Agnostic, OpenAI-First, Sovereign-Ready:** Tầng gọi LLM được trừu tượng hóa trong `rago-provider` với **OpenAI Responses API** (`/v1/responses`) là driver mặc định, đồng thời hỗ trợ plug-in các driver khác (`openai-compat` cho vLLM/SGLang/Ollama/Azure, Anthropic, Gemini) để chạy **Hybrid Model Router** và **Air-Gapped 100% Offline** khi cần.

---

## 2. Sơ đồ chức năng tổng thể (Functional Architecture)

Sơ đồ dưới đây mô tả 6 khối chức năng chính và ranh giới giữa **Lõi bắt buộc (Core)** với **Khối mở rộng tùy chọn (Optional Packs & External Plugins)**.

```mermaid
flowchart TB
    subgraph K1["Khối 1: Bề mặt tương tác & Gateway Plugins (Ngoài Core)"]
        S1["AI Platform Control Plane (REST / SSE / AgentSpec)"]
        S2["TUI Harness App (ratatui + HITL Modal)"]
        S3["External Gateway Plugins (Zalo OA / Teams / Telegram / eOffice)"]
    end

    subgraph K2["Khối 2: Core Orchestration & Multi-Agent (Bắt buộc)"]
        C1["AgentFactory (Build từ AgentSpec / Code)"]
        C2["Agent Runtime Loop (Stream, Parallel Tools, HITL Resume)"]
        C3["Team Engine (Coordinate / Route / Broadcast / Tasks / Handoff)"]
        C4["Workflow Engine (Sequence / Parallel / Condition / Loop)"]
        C5["Gateway SDK Contract (Inbound / Outbound / Approval Trait)"]
    end

    subgraph K3["Khối 3: Guardian & Security Governance (Bắt buộc)"]
        G1["Ingress Guard (Unicode Norm, Injection, MaskVault)"]
        G2["Egress Guard (GuardedStream UTF-8, Canary, N-gram, Model Scrub)"]
        G3["Policy Gate (Deny / Ask / Allow, Taint, Budget, Audit Sink)"]
    end

    subgraph K4["Khối 4: Model Provider, Data & Execution Plane (Bắt buộc)"]
        E1["rago-provider (OpenAI Responses, OpenAI-Compat / Local, Embeddings)"]
        E2["Storage & Knowledge (SQLite / Postgres, RAG VectorStore)"]
        E3["Terminal Harness & Sandbox (FS / Grep / Shell, Seatbelt / bwrap / Docker)"]
        E4["External Extensions (MCP via rmcp + SKILL.md Loader)"]
    end

    subgraph K5["Khối 5: Enterprise Module Pack (Tùy chọn bật/tắt)"]
        EP1["Hybrid Model Router (OpenAI Public vs On-Prem / Air-Gapped)"]
        EP2["Enterprise IAM (SSO OIDC / SAML / LDAP, RAG Doc-ACL, Multi-level HITL)"]
        EP3["Tamper-Evident Audit (blake3 Hash-Chain + SIEM Syslog / CEF)"]
    end

    subgraph K6["Khối 6: Gov-VN Compliance Pack (Tùy chọn bật/tắt)"]
        GV1["AI Risk Tier (Luật AI 134/2025: Low/Med/High, Watermark, 72h Alert)"]
        GV2["Data Security VN (5 Cấp độ + High-Water Mark, VN PII Pack, Right-to-Erasure)"]
        GV3["Admin Docs VN (OCR PDF Dấu đỏ, Số hiệu/Hiệu lực, Strict Grounded, VNeID)"]
    end

    S1 --> C1
    S2 --> C1
    S3 --> C5
    C5 --> C1
    C1 --> C2
    C1 --> C3
    C1 --> C4
    C3 --> C2
    C4 --> C2
    C4 --> C3

    C2 --> G1
    G1 --> E1
    E1 --> G2
    G2 --> C5
    G2 --> S1
    G2 --> S2

    C2 --> G3
    G3 --> E3
    G3 --> E4
    C2 --> E2

    EP1 -. "Hook" .-> E1
    EP2 -. "Hook" .-> G3
    EP2 -. "Hook" .-> E2
    EP3 -. "Hook" .-> G3
    GV1 -. "Hook" .-> G2
    GV2 -. "Hook" .-> G1
    GV2 -. "Hook" .-> EP1
    GV3 -. "Hook" .-> E2
```

---

## 3. Thiết kế chi tiết Module theo từng Khối

### Khối 1: Core Orchestration & Multi-Agent (`rago-core`, `rago-agent`, `rago-team`, `rago-workflow`, `rago-macros`)

**Mục tiêu:** Cung cấp động cơ thực thi thống nhất cho cả Single Agent, Multi-Agent Team và Workflow xác định, dựng được từ code Rust hoặc cấu hình khai báo `AgentSpec` của AI Platform.

```mermaid
flowchart LR
    SPEC["AgentSpec (YAML / JSON / DB)"] --> FAC["AgentFactory"]
    FAC --> MEM["Trait Member"]
    MEM --> AG["Agent (Single Loop)"]
    MEM --> TM["Team (Nested Members)"]
    AG --> WF["Workflow Steps (Sequence / Parallel / Condition / Loop)"]
    TM --> WF
    AG --> EVT["Unified RunEvent Stream"]
    TM --> EVT
    WF --> EVT
```

**Thiết kế từng module trong Khối 1:**

| Crate | Trách nhiệm chính | Chức năng & Cơ chế kỹ thuật |
| --- | --- | --- |
| `rago-core` | Hợp đồng lõi & Extension Hooks | Định nghĩa `Model`, `Tool`, `Member`, `Storage`, `RunEvent`, `RunContext`, `AgentSpec`, `Error`, cùng 5 Hook Trait mặc định `NoOp` (`ModelRouterHook`, `RagFilterHook`, `ComplianceHook`, `AuditExporter`, `PiiDetectorPlugin`). |
| `rago-agent` | Vòng lặp thực thi Agent | Hỗ trợ `run()`, `run_stream()`, `run_typed<T>()`; thực thi nhiều tool song song (`join_all`); nén ngữ cảnh tự động khi tiệm cận trần token; tạm dừng và khôi phục (`pause/resume`) từ `CheckpointStore` khi gặp HITL. |
| `rago-team` | Điều phối Multi-Agent | Chung trait `Member` cho `Agent` và `Team` (hỗ trợ Nested Team); 4 chế độ `Coordinate`, `Route`, `Broadcast`, `Tasks`; hỗ trợ Handoff & Background Sub-agent; ép **Least-Privilege & Budget Inheritance** (sub-agent không vượt quyền/ngân sách cha) và chọn **Isolated vs Shared Context**. |
| `rago-workflow` | Pipeline xác định | `enum Step` gồm `Agent`, `Team`, `Fn`, `Sequence`, `Parallel`, `Condition`, `Loop`; truyền `WorkflowState` có kiểu; lưu checkpoint sau từng bước để phục hồi khi lỗi mạng hoặc chờ duyệt giữa chừng. |
| `rago-macros` | Developer Experience | Proc-macro `#[tool]` đọc chữ ký hàm async Rust và doc comment để tự sinh struct implement `Tool` + JSON Schema (`schemars`). |

---

### Khối 2: Guardian & Security Governance (`rago-guardian`, `rago-security`)

**Mục tiêu:** Bảo vệ toàn diện chống moi system instructions, che giấu base model, masking PII/secret 2 chiều ngay trên SSE streaming, và kiểm soát chặt mọi hành vi gọi tool/shell của Agent.

```mermaid
flowchart LR
    IN["User Input"] --> N["Unicode Normalizer"]
    N --> INJ["Injection Check (Rule + ONNX)"]
    INJ --> MV["MaskVault (PII -> Token)"]
    MV --> LLM["LLM Provider + Canary"]
    LLM --> SB["GuardedStream (64-128B UTF-8 Holdback)"]
    SB --> CHK["Canary + N-gram Leak + Model Scrubber"]
    CHK --> UM["Selective Unmask / Redact"]
    UM --> OUT["Safe SSE Output"]
```

**Thiết kế từng module trong Khối 2:**

| Crate | Thành phần con | Chức năng chi tiết | Crate Rust chính |
| --- | --- | --- | --- |
| `rago-guardian` | `Normalizer` | Chuẩn hóa `NFKC`, xóa ký tự zero-width/invisible, giải mã thử Base64/Hex đáng ngờ để chống lách bộ lọc. | `unicode-normalization` |
| `rago-guardian` | `PromptLeakGuard` | **Canary Token** sinh động theo phiên + **N-gram Fingerprint** (cửa sổ 5–7 từ băm bằng `ahash` so khớp trực tiếp với system prompt). | `aho-corasick`, `ahash` |
| `rago-guardian` | `ModelIdentityScrubber` | Quét `O(n)` các dấu hiệu tự khai (`OpenAI`, `GPT-*`, `ChatGPT`, tên tool/skill nội bộ) để rewrite thành `brand_name` hoặc block. | `aho-corasick` |
| `rago-guardian` | `MaskVault` | Masking 2 chiều PII/Secret (regex + kiểm tra Luhn + Shannon Entropy), mở rộng được qua `PiiDetectorPlugin`; xóa sạch RAM ngay khi drop. | `regex`, `zeroize` |
| `rago-guardian` | `GuardedStream` | Bộ đệm giữ trễ 64–128 bytes an toàn ranh giới UTF-8 (tiếng Việt/emoji) + cửa sổ kiểm tra 512 bytes; hủy ngay stream qua `CancellationToken` khi phát hiện vi phạm. | `tokio`, `futures` |
| `rago-guardian` | `MlInjectionGuard` *(tùy chọn)* | Phân loại Prompt Injection/Jailbreak chạy local trên CPU (~10–30 ms) bằng mô hình ONNX lượng tử hóa. | `ort`, `tokenizers` |
| `rago-security` | `PolicyGate` | Đánh giá `Deny > Ask > Allow` theo `ToolCapability` (`ReadFs`, `WriteFs`, `ExecShell`, `Network`, `ExternalWrite`), đường dẫn (`globset`) và đối số lệnh; có Session Approval Cache. | `toml`, `globset` |
| `rago-security` | `Taint & Budget Guard` | Gắn nhãn `Untrusted` khi đọc dữ liệu web/MCP để tự nâng `Allow -> Ask` với tool có nguy cơ rò rỉ; khóa trần turns/tokens/cost và ngắt vòng lặp tool vô hạn. | `tokio_util`, `tracing` |

---

### Khối 3: Model Provider, Data, Terminal Harness & External Extensions (`rago-provider`, `rago-storage`, `rago-knowledge`, `rago-harness`, `rago-mcp`, `rago-skills`)

**Mục tiêu:** Cung cấp tầng LLM Provider đa driver (mặc định OpenAI Responses API, dễ mở rộng sang model nội bộ/hãng khác), lưu trữ bền vững, RAG, môi trường thực thi terminal cô lập cấp OS, và khả năng mở rộng hệ sinh thái qua MCP + `SKILL.md`.

**Thiết kế từng module trong Khối 3:**

| Crate | Trách nhiệm chính | Chức năng & Điểm kỹ thuật then chốt |
| --- | --- | --- |
| `rago-provider` | Tầng LLM & Embedding Provider đa driver | Quản lý `ProviderRegistry` và các driver bật/tắt bằng Cargo feature: **`openai`** (mặc định — OpenAI `/v1/responses` non-stream + SSE + `/v1/embeddings`), **`openai-compat`** (vLLM, SGLang, Ollama, LiteLLM, Azure cho On-Prem/Air-Gapped), và mở rộng được cho `anthropic`/`gemini`/custom driver. Tích hợp chung: chuẩn hóa `schemars` cho strict JSON Schema, retry backoff có jitter, **scrub toàn bộ raw error/header** để không lộ tên model hay nhà cung cấp. |
| `rago-storage` | Lưu trữ bền vững (`sqlx`) | Hỗ trợ `InMemory` (test), `SQLite` (TUI/single-node), `PostgreSQL` (Platform); quản lý 4 nhóm bảng `sessions/messages`, `runs/checkpoints`, `memories`, `audit_logs` với migration tự động. |
| `rago-knowledge` | Knowledge Base & RAG | Đọc tài liệu, chunking theo cấu trúc + overlap, `VectorStore` trait (`InMemory`, `PgVector`, `Qdrant`); hỗ trợ cả Auto-RAG và Agentic RAG (`search_knowledge`), tích hợp `RagFilterHook` để ép lọc quyền. |
| `rago-harness` | Base Toolset & OS Sandbox | Bộ tool nền (`read_file`, `write_file`, `edit_file`, `list_dir`/`glob`, `grep_search`, `exec_command`, `job_status`/`kill`); **Workspace Root Jail** (`canonicalize` + chặn symlink escape); lọc sạch env (không lộ API key); `process_group`/`killpg` + `portable-pty`; strip ANSI + truncation + spill-to-file; command AST inspection (`tree-sitter-bash`); `SandboxBackend` (`Direct`, `Seatbelt` macOS, `Bubblewrap`/`landlock` Linux, `Docker` production). |
| `rago-mcp` | External MCP Client | Xây trên SDK chính thức **`rmcp`** (`stdio` + Streamable HTTP + OAuth 2.0); wrap MCP tool thành `Tool` có prefix namespace (`<server>__<tool>`), gán mặc định `Untrusted`, tự restart process `stdio` khi crash. |
| `rago-skills` | External Skills (`SKILL.md`) | Parse `SKILL.md` (YAML frontmatter + Markdown body + `scripts/` + `references/`); **Progressive Disclosure** qua meta-tool `load_skill` và `read_skill_resource`; pin version + ghi `blake3` hash vào audit log; tách namespace chống ghi đè skill lõi. |

---

### Khối 4: Surfaces & Decoupled Gateway Plugin Architecture (`rago-gateway-sdk`, `rago-server`, `rago-tui`)

**Mục tiêu:** Giữ Core hoàn toàn độc lập với mọi nền tảng nhắn tin, cho phép người dùng tự do viết plugin cho bất kỳ kênh nào (Telegram, Zalo OA, Teams, Slack, eOffice, Cổng dịch vụ công).

```mermaid
flowchart LR
    subgraph EXT["Plugin ngoài Core (Người dùng tự gắn)"]
        P1["rago-gateway-zalo"]
        P2["rago-gateway-telegram"]
        P3["rago-gateway-teams"]
        P4["Custom Webhook / gRPC Adapter (eOffice / ERP)"]
    end

    subgraph CORE_GW["Trong SDK"]
        SDK["rago-gateway-sdk (Trait GatewayPlugin)"]
        HOST["GatewayHost (Session Map, Throttle, HITL Router)"]
    end

    P1 --> SDK
    P2 --> SDK
    P3 --> SDK
    P4 --> HOST
    SDK --> HOST
    HOST --> ENG["Rago Core RuntimeEngine"]
```

**Hợp đồng `rago-gateway-sdk`:**

```rust
#[async_trait::async_trait]
pub trait GatewayPlugin: Send + Sync {
    fn channel_id(&self) -> &str; // vd: "zalo_oa", "telegram", "teams", "eoffice"
    async fn start(&self, sink: InboundSink) -> Result<(), GatewayError>;
    async fn send_delta(&self, target: &ChannelTarget, delta: &OutboundDelta) -> Result<(), GatewayError>;
    async fn send_approval_prompt(&self, target: &ChannelTarget, prompt: &ApprovalPrompt) -> Result<(), GatewayError>;
    async fn send_final(&self, target: &ChannelTarget, output: &RunOutput) -> Result<(), GatewayError>;
}
```

- **`rago-server` (AI Platform Control Plane):** `axum` REST/SSE, multi-tenant auth, `AgentFactory::from_spec` hỗ trợ hot-reload, OpenAPI (`utoipa`), OpenTelemetry exporter, và Webhook/gRPC bridge cho external gateway viết bằng ngôn ngữ bất kỳ.
- **`rago-tui` (Terminal Harness App):** `ratatui` + `crossterm`, hiển thị streaming Markdown, cây sub-agent/tool call song song, diff viewer trước khi ghi file, thanh token/cost/sandbox và hộp thoại HITL duyệt nhanh (`[Y]`/`[A]`/`[N]`).

---

### Khối 5: Enterprise Module Pack — `rago-enterprise` (Tùy chọn bật/tắt)

**Mục tiêu:** Bổ sung các yêu cầu vận hành cấp tập đoàn, ngân hàng và tổ chức quy mô lớn thông qua các feature flag độc lập.

| Feature Flag | Runtime Toggle | Chức năng chi tiết khi BẬT | Khi TẮT (`NoOp`) |
| --- | --- | --- | --- |
| `enterprise-routing` | `modules.enterprise_routing` | **`ModelRouter` lai (Cloud + On-Prem):** Định tuyến động giữa driver `openai` (Public) và driver `openai-compat` (vLLM, SGLang, Ollama nội bộ) trong `rago-provider` theo chính sách tenant hoặc cấp độ dữ liệu; hỗ trợ **Air-Gapped Mode** khóa cứng mọi kết nối Internet ra ngoài. | Gọi trực tiếp provider mặc định. |
| `enterprise-iam` | `modules.enterprise_iam` | **SSO** (`OIDC`, `SAML 2.0`, `LDAP/AD`); **Document-Level ACL** ép pre-filter quyền phòng ban/chức vụ vào mọi truy vấn RAG; **Multi-level HITL Approval** (duyệt nhiều cấp); **Department Chargeback/Quota** (hạn mức token/chi phí theo đơn vị). | Auth API key đơn giản, không lọc ACL trên RAG, HITL 1 cấp. |
| `enterprise-audit` | `modules.enterprise_audit` | **Tamper-Evident Audit Log** dùng hash-chain `blake3` (phát hiện mọi hành vi sửa/xóa log trái phép) + **SIEM Exporter** đẩy chuẩn `Syslog` / `CEF` / `OTLP` về Splunk, QRadar, Elastic. | Ghi log cục bộ bình thường qua `tracing`/SQLite. |

---

### Khối 6: Gov-VN Compliance Pack — `rago-gov-vn` (Tùy chọn bật/tắt)

**Mục tiêu:** Đáp ứng trực tiếp khung pháp lý AI và dữ liệu của Việt Nam cùng đặc thù văn bản hành chính công; chỉ biên dịch và kích hoạt cho các triển khai Chính phủ / Hạ tầng trọng yếu / Doanh nghiệp tuân thủ cao.

| Feature Flag | Runtime Toggle | Cơ sở pháp lý & Chức năng khi BẬT | Khi TẮT (`NoOp`) |
| --- | --- | --- | --- |
| `gov-vn-compliance` | `gov_vn.enforce_ai_risk_tier` | **Luật Trí tuệ nhân tạo 134/2025/QH15 & NĐ 142/2026/NĐ-CP:** Phân loại 3 mức rủi ro AI (`Low`, `Medium`, `High`) trong `AgentSpec`; tự động ép HITL bắt buộc cho Agent rủi ro cao; gắn nhãn/watermark nhận diện nội dung AI; kích hoạt **72h Incident Alert Hook** báo sự cố nghiêm trọng. | Bỏ qua kiểm tra mức rủi ro AI và watermark. |
| `gov-vn-data-sec` | `gov_vn.data_classification_hwm`, `gov_vn.vn_pii_pack` | **Luật An ninh dữ liệu 39/2026/QH16:** Gắn nhãn **5 cấp độ rủi ro dữ liệu** + quy tắc **High-Water Mark** (dữ liệu hỗn hợp tự nâng lên cấp cao nhất, Cấp 3+ bắt buộc định tuyến On-Prem, mã hóa & phân vùng). **Luật Bảo vệ dữ liệu cá nhân 91/2025/QH15:** Nạp **VN PII Pack** (CCCD 12 số, MST, BHYT, biển số xe, STK nội địa) vào `MaskVault` + API **Right-to-Erasure** xóa sạch không thể khôi phục trên toàn bộ DB & VectorStore. | Dùng `MaskVault` cơ bản, không phân cấp dữ liệu 5 mức. |
| `gov-vn-docs` | `gov_vn.strict_grounded_mode`, `gov_vn.admin_docs` | **Đặc thù hành chính công VN:** Adapter OCR tiếng Việt cho PDF scan dấu đỏ/bảng biểu; quản lý metadata **Số hiệu + Ngày ban hành + Hiệu lực văn bản** (ưu tiên văn bản còn hiệu lực, trích dẫn đúng Điều/Khoản); **Strict Grounded Citation Mode** (không có bằng chứng trong nguồn nội bộ thì từ chối trả lời); hook mở rộng định danh **VNeID**. | Đọc tài liệu chuẩn, cho phép suy luận mở. |

---

## 4. Ba Profile triển khai mẫu từ cùng một Core SDK

| Profile | Cargo Features bật | Đối tượng sử dụng | Đặc trưng vận hành |
| --- | --- | --- | --- |
| **1. `Standard`** | `core`, `provider-openai`, `guardian`, `security`, `harness`, `mcp`, `skills`, `sqlite`, `tui` | Startup, Dev, Coding/Ops TUI Agent | Siêu nhẹ, 1 binary duy nhất, không chứa code Enterprise/Gov. |
| **2. `Enterprise`** | `Standard` + `provider-openai-compat`, `server`, `postgres`, `enterprise-routing`, `enterprise-iam`, `enterprise-audit` + Gateway Plugins rời | Tập đoàn, Ngân hàng, Doanh nghiệp vừa & lớn | Multi-tenant AI Platform, SSO, RAG ACL, Hybrid Cloud/On-Prem, SIEM, plugin Zalo/Teams. |
| **3. `Gov-VN Air-Gapped`** | `Enterprise` + `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs`, `docker-sandbox`, `ml-guard` | Bộ/Ban/Ngành, UBND, Cơ quan nhà nước, Hạ tầng trọng yếu | 100% offline không Internet, tuân thủ Luật AI + Luật An ninh dữ liệu + Luật BVDLCN, OCR công văn, Strict Grounded, duyệt nhiều cấp. |

**Ví dụ cấu hình bật/tắt tại runtime (`platform.toml`):**

```toml
[tenant.enterprise_bank]
profile = "enterprise"
enterprise_routing = true
document_acl = true
tamper_evident_audit = true
gov_vn_enabled = false

[tenant.ministry_portal]
profile = "gov-vn"
enterprise_routing = true
air_gapped_only = true
document_acl = true
tamper_evident_audit = true
gov_vn_enabled = true
enforce_ai_risk_tier = true
data_classification_hwm = true
vn_pii_pack = true
strict_grounded_mode = true
```

---

## 5. Điểm mạnh vượt trội so với các framework hiện tại

| Tiêu chí | Rago SDK (Rust) | Agno / LangGraph / OpenAI Agents SDK (Python) | Rig (Rust) |
| --- | --- | --- | --- |
| **Hiệu năng & Air-Gapped** | Single static binary, cold start < 10 ms, RAM thấp, chạy 100% offline (kể cả ONNX Guardian) | Nặng runtime Python/venv, chịu giới hạn GIL, đóng gói air-gapped phức tạp | Nhẹ về binary nhưng thiếu hạ tầng vận hành hoàn chỉnh |
| **Một Core — Đa bề mặt & Plugin** | 1 Core chạy Platform + TUI + Gateway Plugin rời (Zalo, Teams, Telegram, eOffice) qua cùng chuẩn `RunEvent` | Chủ yếu tập trung API backend; TUI và các kênh chat phải tự lắp ghép rời | Chưa có Platform Server, TUI Harness hay Gateway SDK |
| **Guardian & OS Sandbox gốc** | Tích hợp sẵn `GuardedStream` UTF-8 holdback, Canary, N-gram leak, `MaskVault` (`zeroize`), `PolicyGate`, Taint, OS Sandbox | Đa phần chỉ có hook kiểm tra cơ bản; ít xử lý streaming masking & OS sandbox | Chưa tích hợp Guardian, PolicyGate hay Terminal Sandbox |
| **Sẵn sàng Enterprise & Chính phủ VN** | Module hóa bật/tắt sạch sẽ: RAG Doc-ACL, Hybrid Router, Hash-chain Audit/SIEM, tuân thủ Luật AI + Luật BVDLCN + Luật An ninh dữ liệu VN | Không có sẵn các chuẩn tuân thủ dữ liệu, PII và văn bản hành chính Việt Nam | Không có lớp Enterprise IAM, ACL hay Compliance |
| **Mở rộng hệ sinh thái** | Dùng chuẩn mở **MCP (`rmcp`)** + **`SKILL.md`** + **Gateway Webhook/gRPC** để tận dụng tool viết bằng mọi ngôn ngữ | Hệ sinh thái thư viện Python bản địa rất lớn | Hệ sinh thái integration ít hơn Python |

---

## 6. Kế hoạch triển khai chi tiết (6 Milestone / 12 tuần)

### Milestone 1 (Tuần 1–2): Microkernel Core, Extension Hooks & `rago-provider`

- Khởi tạo Workspace với `rago-core` (kèm đủ 5 Extension Hook Trait mặc định `NoOp`), `rago-provider` (kiến trúc `ProviderRegistry` + driver `openai` Responses API + driver `openai-compat`, SSE, strict schema, error scrubbing), `rago-agent`, `rago-macros`.
- **Nghiệm thu:** Unit test xanh với `MockModel` + `wiremock`; khởi tạo Agent từ `agent.yaml`, stream mượt ra CLI và gọi được tool Rust viết bằng `#[tool]`.

### Milestone 2 (Tuần 3–4): Guardian, Security Governance & Storage

- Xây `rago-guardian` (`Normalizer`, `CanaryGuard`, `NgramLeakGuard`, `ModelIdentityScrubber`, `MaskVault` + `zeroize`, `GuardedStream` holdback an toàn UTF-8).
- Xây `rago-security` (`PolicyGate` TOML, `TaintLevel`, `BudgetTracker`, Circuit Breaker, `AuditSink`) và `rago-storage` (`SqliteStore` + HITL checkpoint/resume).
- **Nghiệm thu:** Vượt qua bộ 20+ red-team test (moi prompt trực tiếp/Base64/Unicode lách, hỏi model base, rò rỉ PII/secret trên SSE stream tiếng Việt); restart tiến trình vẫn resume đúng HITL.

### Milestone 3 (Tuần 5–6): Terminal Harness, MCP & Skills

- Xây `rago-harness` (FS/Grep/Shell tools, Workspace Jail, `killpg`/PTY, truncation + spill-to-file, `Seatbelt` & `Bubblewrap` sandbox).
- Xây `rago-mcp` (`rmcp` cho `stdio` + Streamable HTTP) và `rago-skills` (`SKILL.md` progressive disclosure + `blake3` hash audit).
- **Nghiệm thu:** Agent thao tác sửa/test repo thật trong sandbox an toàn, kết nối được MCP server ngoài và tự nạp `SKILL.md`.

### Milestone 4 (Tuần 7–8): Multi-Agent (`Team`, `Workflow`) & Knowledge (RAG)

- Xây `rago-team` (4 chế độ `Coordinate`/`Route`/`Broadcast`/`Tasks`, Nested Team, Handoff, Least-Privilege & Budget Inheritance).
- Xây `rago-workflow` (`Sequence`, `Parallel`, `Condition`, `Loop`) và `rago-knowledge` (Chunker, Embeddings, `PgVector`/`Qdrant` + `RagFilterHook`).
- **Nghiệm thu:** Chạy thành công `Team` 3 Agent và `Workflow` có `Parallel` + `Loop` từ `AgentSpec`; xác minh sub-agent không vượt quyền/ngân sách cha.

### Milestone 5 (Tuần 9–10): TUI Harness, `rago-gateway-sdk` & External Gateway Plugins

- Xây `rago-tui` (`ratatui` streaming, cây tool/sub-agent, diff viewer, HITL modal).
- Xây `rago-gateway-sdk` + `GatewayHost` trong SDK; viết 2 plugin rời mẫu nằm ngoài Core (`rago-gateway-telegram` và `rago-gateway-zalo` / webhook bridge) chứng minh khả năng mở rộng plug-and-play.
- **Nghiệm thu:** Cùng 1 `AgentSpec`/`TeamSpec` chạy đồng thời trên TUI và plugin gateway bên ngoài với đầy đủ Guardian + HITL.

### Milestone 6 (Tuần 11–12): AI Platform Server, `rago-enterprise` & `rago-gov-vn`

- Xây `rago-server` (`axum` REST/SSE, hot-reload `AgentSpec`, OpenAPI, OTLP) + `PostgresStore` + `DockerSandboxBackend` + `ml-guard` (ONNX via `ort`).
- Hoàn thiện 3 sub-module của `rago-enterprise` (`enterprise-routing`, `enterprise-iam` + RAG Doc-ACL, `enterprise-audit` hash-chain/SIEM).
- Hoàn thiện 3 sub-module của `rago-gov-vn` (`gov-vn-compliance`, `gov-vn-data-sec` + VN PII Pack + Right-to-Erasure, `gov-vn-docs` + OCR/Hiệu lực văn bản/Strict Grounded).
- **Nghiệm thu:** Build thành công đủ 3 profile (`Standard`, `Enterprise`, `Gov-VN Air-Gapped`); chạy kiểm thử hoàn toàn offline trên môi trường Air-Gapped với vLLM nội bộ, xác minh RAG Doc-ACL, High-Water Mark routing và hash-chain audit log.