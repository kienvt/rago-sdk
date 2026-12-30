# Rago SDK (Rust) — Kế hoạch Thiết kế Kỹ thuật & Triển khai Chi tiết

> **Tài liệu nguồn:** [rago_sdk_architecture_design.md](../rago_sdk_architecture_design.md)
> **Ghi chú kiến trúc (từ sau `v0.4.0`):** `apps/rago-cli` và các external gateway plugins (`rago-gateway-telegram`, `rago-gateway-zalo`) đã được tách sang repo sản phẩm riêng **[kienvt/rago-studio](https://github.com/kienvt/rago-studio)** để giữ `rago-sdk` thuần túy là SDK lõi.
> **Mục tiêu:** Chuyển hóa tài liệu kiến trúc tổng thể thành bản thiết kế kỹ thuật chi tiết (Workspace layout, Trait contracts, Feature matrix, Data schema, Security invariants, 6-Milestone WBS) để **Antigravity AI Agent** có thể triển khai từng bước nhất quán, không lệch kiến trúc.

---

## 1. Tóm tắt 4 Nguyên tắc Kiến trúc Bất biến

Mọi PR, crate mới, hoặc chỉnh sửa trong repo **bắt buộc** tuân thủ 4 bất biến:

1. **Microkernel + Extension Hooks (Zero-Overhead Toggle):**
   - `rago-core` chỉ chứa hợp đồng lõi và 5 Hook Trait mặc định `NoOp`.
   - Toàn bộ tính năng `rago-enterprise` và `rago-gov-vn` tách riêng crate, bật/tắt kép qua **Cargo feature flags** (compile-time) và **`platform.toml` / `AgentSpec`** (runtime).
   - Binary biên dịch theo profile `Standard` **tuyệt đối không link** bất kỳ mã nguồn nào từ `rago-enterprise` hoặc `rago-gov-vn`.
2. **Transport-Agnostic & Gateway Plugin:**
   - Core (`rago-core`, `rago-agent`, `rago-team`, `rago-workflow`) không phụ thuộc Telegram, Zalo, Teams, Slack, hay bất kỳ kênh chat nào.
   - Mọi kênh giao tiếp là plugin ngoài Core implement `rago_gateway_sdk::GatewayPlugin` hoặc nối qua Webhook/gRPC bridge của `rago-server`.
3. **Security & Guardian by Design:**
   - 100% luồng vào/ra LLM đi qua `rago-guardian` (bao gồm cả SSE streaming với holdback an toàn ranh giới UTF-8).
   - 100% hành động gọi tool/shell/MCP đi qua `rago-security` (`PolicyGate`, `TaintLevel`, `BudgetTracker`, HITL Checkpoint) và OS Sandbox (`rago-harness`).
4. **Provider-Agnostic, OpenAI-First, Sovereign-Ready:**
   - `rago-provider` trừu tượng hóa tầng LLM; driver mặc định là `openai` (**OpenAI Responses API `/v1/responses`**), hỗ trợ plug-in `openai-compat` (vLLM/SGLang/Ollama/Azure) và các driver khác (`anthropic`/`gemini`) để chạy **Hybrid Model Router** và **100% Air-Gapped Offline**.

---

## 2. Cấu trúc Cargo Workspace & Đồ thị Phụ thuộc (Crate DAG)

### 2.1 Cấu trúc thư mục Workspace đề xuất

```text
rago-sdk/
├── Cargo.toml                         # Workspace root + [workspace.dependencies] + [workspace.lints]
├── AGENTS.md                          # Workspace rules cho Antigravity
├── docs/
│   ├── DESIGN_PLAN.md                 # Tài liệu này
│   ├── MILESTONE_CHECKLIST.md         # Checklist thực thi chi tiết M1–M6
│   └── ANTIGRAVITY_SETUP.md           # Hướng dẫn vận hành Antigravity + Plugins/Skills/MCP
├── .agents/                           # Antigravity Customizations (Plugins, Skills, Hooks)
│   ├── plugins/
│   │   ├── rago-rust-engineering/
│   │   ├── rago-security-guardian/
│   │   └── rago-platform-compliance/
│   └── skills/
│       └── rago-milestone-driver/
├── crates/
│   ├── rago/                          # Meta-facade crate re-export theo Profile features
│   ├── rago-core/                     # Khối 1: Core traits, types, AgentSpec, 5 NoOp Extension Hooks
│   ├── rago-macros/                   # Khối 1: Proc-macro #[tool] + schemars generator
│   ├── rago-agent/                    # Khối 1: Agent Runtime Loop, Parallel Tools, Context Compaction, HITL
│   ├── rago-team/                     # Khối 1: Multi-Agent Team (Coordinate/Route/Broadcast/Tasks, Nested)
│   ├── rago-workflow/                 # Khối 1: Deterministic Workflow (Sequence/Parallel/Condition/Loop)
│   ├── rago-guardian/                 # Khối 2: Normalizer, Canary, N-gram, Scrubber, MaskVault, GuardedStream, ONNX
│   ├── rago-security/                 # Khối 2: PolicyGate, TaintLevel, BudgetTracker, CircuitBreaker, AuditSink
│   ├── rago-provider/                 # Khối 3: ProviderRegistry, openai (/v1/responses), openai-compat, embeddings
│   ├── rago-storage/                  # Khối 3: Storage/CheckpointStore (InMemory, SQLite, Postgres via sqlx)
│   ├── rago-knowledge/                # Khối 3: Document Loader, Chunker, VectorStore (InMemory/PgVector/Qdrant)
│   ├── rago-harness/                  # Khối 3: FS/Grep/Shell tools, Workspace Jail, PTY, tree-sitter-bash, Sandbox
│   ├── rago-mcp/                      # Khối 3: MCP Client trên rmcp (stdio + Streamable HTTP + OAuth 2.0)
│   ├── rago-skills/                   # Khối 3: SKILL.md parser, Progressive Disclosure, blake3 version audit
│   ├── rago-gateway-sdk/              # Khối 4: GatewayPlugin trait & GatewayHost
│   ├── rago-server/                   # Khối 4: AI Platform Control Plane (axum REST/SSE, utoipa, OTLP, hot-reload)
│   ├── rago-tui/                      # Khối 4: Terminal Harness App (ratatui + crossterm + HITL modal)
│   ├── rago-enterprise/               # Khối 5 (Optional): enterprise-routing, enterprise-iam, enterprise-audit
│   └── rago-gov-vn/                   # Khối 6 (Optional): gov-vn-compliance, gov-vn-data-sec, gov-vn-docs
├── plugins-examples/                  # Gateway plugins NGOÀI Core (không phụ thuộc ngược vào Core internals)
│   ├── rago-gateway-telegram/
│   └── rago-gateway-zalo/
├── configs/                           # Mẫu cấu hình chuẩn
│   ├── agent.example.yaml
│   ├── policy.example.toml
│   └── platform.example.toml
└── scripts/
    └── bootstrap_dev_env.sh           # Cài đặt Rust toolchain & cargo subcommands cần thiết
```

### 2.2 Đồ thị phụ thuộc (Crate Dependency DAG)

```mermaid
flowchart BT
    CORE["rago-core"]
    MACROS["rago-macros"]

    PROV["rago-provider"] --> CORE
    GUARD["rago-guardian"] --> CORE
    SEC["rago-security"] --> CORE
    STOR["rago-storage"] --> CORE
    KNOW["rago-knowledge"] --> CORE
    KNOW --> PROV
    HARN["rago-harness"] --> CORE
    HARN --> SEC
    MCP["rago-mcp"] --> CORE
    MCP --> SEC
    SKILLS["rago-skills"] --> CORE
    SKILLS --> SEC

    AGENT["rago-agent"] --> CORE
    AGENT --> PROV
    AGENT --> GUARD
    AGENT --> SEC
    AGENT --> STOR
    AGENT --> KNOW

    TEAM["rago-team"] --> CORE
    TEAM --> AGENT
    TEAM --> SEC

    WF["rago-workflow"] --> CORE
    WF --> AGENT
    WF --> TEAM
    WF --> STOR

    GWSDK["rago-gateway-sdk"] --> CORE
    TUI["rago-tui"] --> CORE
    TUI --> AGENT
    TUI --> TEAM
    TUI --> HARN
    TUI --> STOR

    SRV["rago-server"] --> CORE
    SRV --> AGENT
    SRV --> TEAM
    SRV --> WF
    SRV --> GWSDK
    SRV --> STOR

    ENT["rago-enterprise (optional)"] --> CORE
    ENT --> PROV
    ENT --> SEC
    ENT --> KNOW

    GOV["rago-gov-vn (optional)"] --> CORE
    GOV --> GUARD
    GOV --> SEC
    GOV --> KNOW
    GOV --> STOR
    GOV -. optional .-> ENT

    FACADE["rago (facade)"] --> AGENT
    FACADE --> TEAM
    FACADE --> WF
    FACADE --> MACROS
    FACADE -. feature .-> ENT
    FACADE -. feature .-> GOV

    TG["plugins-examples/rago-gateway-telegram"] --> GWSDK
    ZL["plugins-examples/rago-gateway-zalo"] --> GWSDK
```

**Quy tắc chống vòng phụ thuộc (Acyclic Enforcement):**
- `rago-core` **không phụ thuộc** bất kỳ crate nào khác trong workspace (chỉ phụ thuộc lightweight crates: `serde`, `serde_json`, `async-trait`, `thiserror`, `futures-core`, `uuid`, `chrono`, `tokio-util`, `tracing`, `schemars`).
- `rago-enterprise` và `rago-gov-vn` chỉ implement các Hook Trait định nghĩa trong `rago-core` và được inject ở tầng wiring (`rago` facade / `rago-server` / binary entrypoint).
- `plugins-examples/*` chỉ phụ thuộc `rago-gateway-sdk` + HTTP/bot SDK riêng của kênh chat.

---

## 3. Ma trận Cargo Feature Flags & 3 Profile Triển khai

Trong `crates/rago/Cargo.toml`:

| Feature / Profile | Các crate & features được bật | Kích thước & Đặc trưng |
| --- | --- | --- |
| `provider-openai` *(default)* | `rago-provider/openai` | Driver mặc định OpenAI `/v1/responses` + `/v1/embeddings` |
| `provider-openai-compat` | `rago-provider/openai-compat` | vLLM, SGLang, Ollama, LiteLLM, Azure |
| `sqlite` | `rago-storage/sqlite` | Lưu trữ single-node / TUI |
| `postgres` | `rago-storage/postgres`, `rago-knowledge/pgvector` | Production multi-tenant + PgVector |
| `qdrant` | `rago-knowledge/qdrant` | Vector DB độc lập |
| `ml-guard` | `rago-guardian/ml-guard` (`ort`, `tokenizers`) | Prompt injection classifier ONNX chạy local CPU |
| `docker-sandbox` | `rago-harness/docker` (`bollard`) | Sandbox container cho production / Gov-VN |
| `enterprise-routing` | `rago-enterprise/routing`, `provider-openai-compat` | Hybrid Cloud/On-Prem Router + Air-Gapped lock |
| `enterprise-iam` | `rago-enterprise/iam` | OIDC/SAML/LDAP, RAG Doc-ACL, Multi-level HITL, Quota |
| `enterprise-audit` | `rago-enterprise/audit` | `blake3` hash-chain + SIEM Syslog/CEF/OTLP |
| `gov-vn-compliance` | `rago-gov-vn/compliance` | Luật AI 134/2025: Risk Tier, HITL bắt buộc, Watermark, 72h Alert |
| `gov-vn-data-sec` | `rago-gov-vn/data-sec` | Luật ANDL 39/2026 (5 cấp + HWM) & Luật BVDLCN 91/2025 (VN PII + Right-to-Erasure) |
| `gov-vn-docs` | `rago-gov-vn/docs` | OCR PDF dấu đỏ/bảng biểu, Số hiệu/Hiệu lực, Strict Grounded, VNeID hook |
| **Profile `standard`** | `core`, `provider-openai`, `guardian`, `security`, `harness`, `mcp`, `skills`, `sqlite`, `tui` | 1 static binary gọn nhẹ, **0 dòng code Enterprise/Gov** |
| **Profile `enterprise`** | `standard` + `provider-openai-compat`, `server`, `postgres`, `enterprise-routing`, `enterprise-iam`, `enterprise-audit` | AI Platform multi-tenant + Hybrid Router + SIEM |
| **Profile `gov-vn`** | `enterprise` + `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs`, `docker-sandbox`, `ml-guard` | 100% Air-Gapped offline, tuân thủ trọn bộ pháp lý VN |

---

## 4. Hợp đồng Lõi (`rago-core`) — Core Traits & 5 Extension Hooks

### 4.1 Core Domain Traits

```rust
// 1. Model Trait (Provider-Agnostic)
#[async_trait]
pub trait Model: Send + Sync {
    fn provider_id(&self) -> &str;
    fn model_id(&self) -> &str;
    async fn generate(&self, req: ModelRequest) -> Result<ModelResponse, RagoError>;
    async fn generate_stream(
        &self,
        req: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk, RagoError>>, RagoError>;
}

// 2. EmbeddingModel Trait
#[async_trait]
pub trait EmbeddingModel: Send + Sync {
    fn dimensions(&self) -> usize;
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError>;
}

// 3. Tool Trait (hỗ trợ sinh tự động qua #[tool])
#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition; // name, description, strict JSON schema, capabilities, default_taint
    async fn execute(&self, ctx: &RunContext, args: serde_json::Value) -> Result<ToolOutput, RagoError>;
}

// 4. Member Trait (thống nhất cho Single Agent & Nested Team)
#[async_trait]
pub trait Member: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn capabilities(&self) -> &[ToolCapability];
    async fn run(&self, ctx: RunContext, input: RunInput) -> Result<RunOutput, RagoError>;
    async fn run_stream(
        &self,
        ctx: RunContext,
        input: RunInput,
    ) -> Result<BoxStream<'static, Result<RunEvent, RagoError>>, RagoError>;
}

// 5. Storage & CheckpointStore Traits
#[async_trait]
pub trait Storage: Send + Sync {
    async fn append_message(&self, session_id: &str, msg: &Message) -> Result<(), RagoError>;
    async fn list_messages(&self, session_id: &str, limit: usize) -> Result<Vec<Message>, RagoError>;
    async fn save_checkpoint(&self, cp: &RunCheckpoint) -> Result<(), RagoError>;
    async fn load_checkpoint(&self, run_id: &str) -> Result<Option<RunCheckpoint>, RagoError>;
    async fn append_audit(&self, event: &AuditRecord) -> Result<(), RagoError>;
    async fn erase_subject(&self, tenant_id: &str, subject_id: &str) -> Result<ErasureReport, RagoError>;
}
```

### 4.2 5 Extension Hook Traits (Mặc định `NoOp` — Zero-Overhead)

Mọi hook đều có bản cài đặt `NoOp*` trả về tức thì không cấp phát heap thừa:

1. **`ModelRouterHook`**:
   - Method: `async fn select_route(&self, ctx: &RunContext, req: &RouteRequest) -> Result<RouteDecision, RagoError>`
   - `NoOpModelRouter`: dùng thẳng `(provider_id, model_id)` mặc định trong `AgentSpec`.
   - Khi bật `enterprise-routing` / `gov-vn-data-sec`: kiểm tra `air_gapped_only`, `DataClassification` (Cấp 3+ ép route về `openai-compat` On-Prem), chính sách tenant.
2. **`RagFilterHook`**:
   - Method: `async fn build_filter(&self, ctx: &RunContext, query: &KnowledgeQuery) -> Result<MetadataFilter, RagoError>`
   - `NoOpRagFilter`: trả về `MetadataFilter::None`.
   - Khi bật `enterprise-iam`: ép pre-filter `tenant_id`, `department_ids`, `clearance_level`, `acl_principals`.
   - Khi bật `gov-vn-docs`: ưu tiên văn bản `status == Effective`, lọc theo hiệu lực ngày ban hành.
3. **`ComplianceHook`**:
   - Methods: `on_run_start(&self, ctx, spec) -> Result<ComplianceDirective, RagoError>`, `on_ingress(...)`, `on_egress_finalize(&self, ctx, output) -> Result<RunOutput, RagoError>`, `on_incident(&self, incident) -> Result<(), RagoError>`.
   - `NoOpComplianceHook`: pass-through.
   - Khi bật `gov-vn-compliance`: ép HITL cho `AiRiskTier::High`, gắn AI watermark, kích hoạt **72h Incident Alert Hook**.
   - Khi bật `gov-vn-data-sec`: theo dõi **High-Water Mark** (5 cấp độ dữ liệu) trong suốt vòng đời `RunContext`.
4. **`AuditExporter`**:
   - Method: `async fn export(&self, record: &AuditRecord) -> Result<(), RagoError>`
   - `NoOpAuditExporter`: chỉ ghi `tracing` cục bộ.
   - Khi bật `enterprise-audit`: tính `blake3` hash-chain (`prev_hash || canonical_json(record)`) và đẩy Syslog / CEF / OTLP.
5. **`PiiDetectorPlugin`**:
   - Method: `fn detect(&self, text: &str) -> Vec<PiiSpan>` (trả về byte range an toàn UTF-8, `entity_type`, `confidence`).
   - `NoOpPiiDetector`: rỗng (chỉ chạy regex/Luhn/entropy cơ bản của `MaskVault`).
   - Khi bật `gov-vn-data-sec`: nạp **VN PII Pack** (CCCD 12 số kèm kiểm tra mã tỉnh/thế kỷ, MST 10/13 số, mã BHYT 10/15 ký tự, biển số xe VN, STK ngân hàng nội địa).

### 4.3 Unified `RunEvent` Stream & `AgentSpec`

- **`RunEvent`** (enum tuần tự hóa được qua `serde` cho cả TUI, REST SSE, và GatewayHost):
  - `RunStarted { run_id, session_id, agent_id }`
  - `TextDelta { text }` *(đã đi qua `GuardedStream`)*
  - `ToolCallRequested { call_id, tool_name, args_redacted }`
  - `ToolCallCompleted { call_id, tool_name, status, duration_ms }`
  - `ApprovalRequired { checkpoint_id, tool_name, capability, summary, diff_preview }`
  - `SubAgentEvent { parent_run_id, child_agent_id, event: Box<RunEvent> }`
  - `GuardianIntervention { kind, action, reason_code }`
  - `UsageUpdated { prompt_tokens, completion_tokens, estimated_cost_usd }`
  - `RunCompleted { output }` / `RunPaused { checkpoint_id }` / `RunFailed { error_code, safe_message }`
- **`AgentSpec`** (YAML/JSON/DB):
  - `id`, `name`, `brand_name`, `instructions`, `model` (provider, model_id, temperature, max_tokens), `tools`, `mcp_servers`, `skills`, `policy_profile`, `budget` (max_turns, max_tokens, max_cost_usd), `guardian` (enabled, block_model_identity, mask_pii, canary), `ai_risk_tier` (`Low`/`Medium`/`High`), `data_classification` (1..=5), `strict_grounded`.

---

## 5. Thiết kế Chi tiết Theo 6 Khối Chức năng

### Khối 1: Core Orchestration (`rago-agent`, `rago-team`, `rago-workflow`, `rago-macros`)
- **`rago-agent`**:
  - Vòng lặp chuẩn: `Ingress Guard -> Compliance on_run_start -> Context Builder (History + Auto-RAG + Skills metadata) -> ModelRouterHook -> Model::generate_stream -> GuardedStream -> Tool Dispatch`.
  - **Parallel Tool Execution:** Khi LLM trả về nhiều `function_call` trong 1 turn, đánh giá `PolicyGate` cho từng call: nếu tất cả `Allow`, chạy song song qua `futures::future::join_all` (có giới hạn concurrency); nếu bất kỳ call nào `Ask`, lưu `RunCheckpoint` vào `Storage` và phát `RunEvent::ApprovalRequired` + `RunPaused`.
  - **HITL Resume:** `Agent::resume(checkpoint_id, ApprovalDecision)` khôi phục đúng message stack, taint state, budget state, và `MaskVault` scope (hoặc re-mask an toàn) ngay cả sau khi tiến trình khởi động lại.
  - **Context Compaction:** Theo dõi token usage; khi vượt ngưỡng cấu hình (vd 80% context window), tự động tóm tắt các lượt cũ giữ nguyên system instructions + recent tool outputs + pinned facts.
  - **`run_typed<T: DeserializeOwned + JsonSchema>()`**: Tự động sinh strict JSON Schema qua `schemars` và truyền vào `text.format` của OpenAI Responses API.
- **`rago-team`**:
  - `Team` implement `Member` giống `Agent` → hỗ trợ **Nested Team** bất kỳ độ sâu (có giới hạn `max_depth`).
  - 4 chế độ điều phối:
    1. `Coordinate`: Leader phân rã nhiệm vụ, giao việc cho members qua meta-tool `delegate_to_member`, tổng hợp kết quả.
    2. `Route`: Router chọn đúng 1 member phù hợp nhất để xử lý trọn vẹn.
    3. `Broadcast`: Gửi cùng input song song tới tất cả members (`join_all`) và gom kết quả.
    4. `Tasks`: Bảng công việc dùng chung (`TaskBoard` với dependency DAG), các members tự nhận việc theo năng lực.
  - **Least-Privilege & Budget Inheritance:** Khi tạo `child_ctx` từ `parent_ctx`:
    - `child.capabilities = parent.capabilities ∩ member.capabilities` (không bao giờ cấp thêm quyền ngoài cha).
    - `child.budget = min(member.budget, parent.remaining_budget)` và tiêu thụ của con trừ trực tiếp vào `Arc<AtomicBudget>` của cha.
    - `child.taint = max(parent.taint, child.taint)` và `child.data_classification = max(parent.data_classification, child.data_classification)`.
    - Chọn rõ `ContextMode::Isolated` (chỉ nhận task brief) hoặc `ContextMode::Shared` (đọc lịch sử chung có lọc quyền).
  - Hỗ trợ **Handoff** (chuyển phiên trực tiếp) và **Background Sub-agent** (spawn tác vụ nền báo sự kiện qua channel).
- **`rago-workflow`**:
  - `enum Step`: `Agent(Arc<Agent>)`, `Team(Arc<Team>)`, `Fn(StepFn)`, `Sequence(Vec<Step>)`, `Parallel(Vec<Step>)`, `Condition { predicate, then_branch, else_branch }`, `Loop { body, until, max_iters }`.
  - `WorkflowState<S: Serialize + DeserializeOwned + Send + Sync>` lưu checkpoint sau **mỗi bước** trong `Storage`, cho phép resume đúng bước dang dở khi gặp lỗi mạng hoặc HITL pause.
- **`rago-macros`**:
  - `#[tool(capability = "read_fs", taint = "trusted")]` đọc doc comment (`///`), tên hàm, tham số `async fn my_tool(ctx: &RunContext, path: String) -> Result<String, RagoError>` → sinh struct `MyTool`, struct `MyToolArgs` derive `Deserialize + JsonSchema`, và `impl Tool for MyTool`.

### Khối 2: Guardian & Security Governance (`rago-guardian`, `rago-security`)
- **`rago-guardian`**:
  - **Ingress Pipeline:**
    1. `Normalizer`: `unicode_normalization::UnicodeNormalization::nfkc`, loại bỏ ký tự zero-width (`\u{200B}..\u{200F}`, `\u{202A}..\u{202E}`, `\u{FEFF}`, tag chars `U+E0000..U+E007F`), phát hiện & giải mã thử các chuỗi Base64/Hex đáng ngờ (>= 24 ký tự) để quét injection trên bản giải mã.
    2. `InjectionGuard`: Lớp rule-based (Aho-Corasick + regex đa ngôn ngữ Anh/Việt) luôn bật + lớp tùy chọn `MlInjectionGuard` (`feature = "ml-guard"`, dùng `ort` + `tokenizers` chạy mô hình ONNX lượng tử hóa trên CPU ~10–30 ms).
    3. `MaskVault`: Lưu map `placeholder <-> SecretString` (bọc bằng `zeroize::Zeroizing<String>` — tự xóa sạch RAM khi `Drop`). Hỗ trợ regex cơ bản (email, SĐT, thẻ tín dụng kiểm tra Luhn, API keys/JWT kiểm tra Shannon Entropy > 4.5) + tất cả `PiiDetectorPlugin` gắn thêm.
  - **Egress Streaming (`GuardedStream`):**
    1. Nhận từng chunk UTF-8 từ `ModelStreamChunk`.
    2. Đẩy vào `pending_buf: String`, **giữ lại (holdback) 64–128 bytes cuối** tính theo ranh giới ký tự UTF-8 hợp lệ (`floor_char_boundary` — tuyệt đối không cắt giữa ký tự tiếng Việt 2–3 bytes hay emoji 4 bytes).
    3. Duy trì **cửa sổ trượt (sliding inspection window) 512 bytes** chạy 3 bộ kiểm tra O(n):
       - `CanaryGuard`: kiểm tra mã canary sinh ngẫu nhiên theo phiên (vd `RAGO_CNY_<hex>`).
       - `NgramLeakGuard`: so khớp cửa sổ 5–7 từ băm bằng `ahash` với tập n-gram của `system_instructions`.
       - `ModelIdentityScrubber`: `aho-corasick` quét các dấu hiệu tự khai (`OpenAI`, `GPT-4`, `GPT-5`, `ChatGPT`, tên internal tool/skill) → rewrite thành `brand_name` hoặc abort.
    4. Khi phát hiện vi phạm mức `Block`: kích hoạt ngay `CancellationToken::cancel()`, xả thông báo an toàn đã cấu hình, ghi `GuardianIntervention` vào audit.
    5. `Selective Unmask / Redact`: trước khi trả phần an toàn ra khỏi holdback, tùy chính sách (`unmask_for_authorized_user` vs `keep_redacted`) khôi phục hoặc giữ nguyên token đã che; khi kết thúc stream (`EOS`) xả nốt phần holdback đã qua kiểm tra.
- **`rago-security`**:
  - `PolicyGate`: Đọc file `policy.toml`; ưu tiên tuyệt đối **`Deny > Ask > Allow`**. Khớp theo `(ToolCapability, tool_name, path_glob via globset, command_pattern)`. Có `SessionApprovalCache` (cho nút `[A]` Always Allow trong phiên).
  - `TaintTracker`: `enum TaintLevel { Trusted = 0, External = 1, Untrusted = 2 }`. Mọi output từ web/MCP mặc định `Untrusted`. Khi `ctx.taint >= Untrusted`, mọi tool có capability `WriteFs`, `ExecShell`, `Network`, `ExternalWrite` tự động nâng quyết định `Allow -> Ask` (chống indirect prompt injection exfiltration).
  - `BudgetTracker & CircuitBreaker`: Khóa cứng `max_turns`, `max_tokens`, `max_cost_usd`; phát hiện vòng lặp tool vô hạn (cùng `(tool_name, args_hash)` lặp >= N lần liên tiếp hoặc lỗi liên tiếp) và ngắt an toàn.
  - `AuditSink`: Giao diện ghi log bảo mật vào `Storage` + fan-out sang `AuditExporter`.

### Khối 3: Provider, Storage, Knowledge, Harness, MCP & Skills
- **`rago-provider`**:
  - `ProviderRegistry`: Đăng ký driver theo tên (`"openai"`, `"openai-compat"`, custom).
  - Driver `openai` (mặc định):
    - `POST /v1/responses` (non-stream & SSE streaming): map `instructions`, `input`, `tools` (flattened), `text.format` (strict JSON schema), xử lý đầy đủ sự kiện SSE (`response.output_text.delta` / `response.text.delta`, `response.output_item.added`, `response.function_call_arguments.delta`, `response.output_item.done`, `response.completed`, `error`).
    - `POST /v1/embeddings` cho `EmbeddingModel`.
  - Driver `openai-compat`: hỗ trợ `/v1/chat/completions` & `/v1/responses` tùy endpoint (vLLM, SGLang, Ollama, LiteLLM, Azure OpenAI) kèm custom base URL / headers / TLS CA nội bộ cho môi trường On-Prem/Air-Gapped.
  - **Strict Schema Normalizer:** Chuyển đổi output của `schemars` đáp ứng yêu cầu strict mode (`additionalProperties: false`, đưa toàn bộ properties vào `required`, chuyển optional thành union `["T", "null"]`, flatten `$ref` khi cần).
  - **Retry & Error Scrubbing:** Exponential backoff + full jitter cho HTTP 429/5xx; **scrub sạch toàn bộ raw error body & response headers** (loại bỏ tên nhà cung cấp, model id gốc, request-id nhạy cảm) trước khi trả về `RagoError`.
- **`rago-storage` (`sqlx`)**:
  - Backends: `InMemoryStore` (test nhanh), `SqliteStore` (WAL mode, TUI/single-node), `PostgresStore` (Platform multi-tenant).
  - 4 nhóm bảng có migration tự động (`migrations/sqlite/`, `migrations/postgres/`):
    1. `sessions`, `messages` (có `tenant_id`, `subject_id`, `data_classification`)
    2. `runs`, `run_checkpoints` (lưu serialized `AgentState` / `WorkflowState`, `pending_approval`, `taint_level`, `budget_snapshot`)
    3. `memories` (long-term user/agent memory có `subject_id` để xóa theo Right-to-Erasure)
    4. `audit_logs` (có cột `seq_no`, `prev_hash`, `entry_hash` sẵn sàng cho `blake3` hash-chain)
- **`rago-knowledge`**:
  - Pipeline nạp tài liệu: `DocumentLoader` (Markdown/Text/PDF/Docx adapter) → `StructuralChunker` (tách theo heading/đoạn/Điều-Khoản + overlap) → `EmbeddingModel` → `VectorStore`.
  - `VectorStore` trait: `InMemoryVectorStore`, `PgVectorStore` (`pgvector`), `QdrantStore` (`qdrant-client`).
  - Hỗ trợ **Auto-RAG** (nạp trước vào context) và **Agentic RAG** (tool `search_knowledge`). Mọi truy vấn **bắt buộc** gọi `RagFilterHook::build_filter` trước khi tìm kiếm vector (pre-filtering, tuyệt đối không post-filter tránh lộ top-K).
- **`rago-harness`**:
  - Base toolset: `read_file`, `write_file`, `edit_file`, `list_dir`/`glob`, `grep_search`, `exec_command`, `job_status`, `job_kill`.
  - **Workspace Root Jail:** Canonicalize root & target path; kiểm tra từng thành phần symlink chống symlink escape (`path.starts_with(&canonical_root)`).
  - **Shell & PTY Isolation:** Lọc sạch biến môi trường (`env_clear()` + allowlist `PATH`, `LANG`, `TERM`, `HOME` giả — tuyệt đối không lộ `OPENAI_API_KEY`, DB credentials); chạy trong process group riêng (`setsid`/`setpgid`) và diệt toàn bộ cây tiến trình bằng `killpg`; hỗ trợ `portable-pty`; strip ANSI escape codes; giới hạn output (truncation + spill-to-file trong thư mục tạm của phiên).
  - **Command AST Inspection:** Parse lệnh shell bằng `tree-sitter-bash` trước khi đưa qua `PolicyGate` để bóc tách pipeline, subshell `$(...)`, redirection (`>`, `>>`), tránh qua mặt bộ lọc chuỗi đơn giản.
  - **`SandboxBackend` trait:**
    - `DirectSandbox` (dev/test có Workspace Jail + env scrub)
    - `SeatbeltSandbox` (macOS `sandbox-exec` profile khóa FS ngoài workspace & khóa network tùy policy)
    - `BubblewrapSandbox` (Linux `bwrap` + `landlock` namespaces)
    - `DockerSandbox` (`feature = "docker-sandbox"`, container read-only rootfs, `--network=none` cho Air-Gapped, cgroups CPU/RAM limit)
- **`rago-mcp`**:
  - Xây trên SDK chính thức **`rmcp`** (features `client`, `transport-child-process`, `transport-streamable-http-client`, `auth`).
  - Wrap từng MCP tool thành `rago_core::Tool` với tên namespace `<server_id>__<tool_name>`, gán mặc định `TaintLevel::Untrusted`, supervised auto-restart cho `stdio` child process khi crash.
- **`rago-skills`**:
  - Parse `SKILL.md` (YAML frontmatter `name`/`description`/`version` + Markdown body + `scripts/` + `references/`).
  - **Progressive Disclosure:** Chỉ nạp danh sách `(name, description)` vào system context; Agent gọi meta-tool `load_skill` và `read_skill_resource` khi cần.
  - Tính `blake3` hash toàn bộ nội dung skill + pin version, ghi vào `AuditSink`; tách namespace `core:*` vs `ext:*` chống ghi đè skill lõi.

### Khối 4: Surfaces & Gateway SDK (`rago-gateway-sdk`, `rago-server`, `rago-tui`)
- **`rago-gateway-sdk`**:
  - Trait `GatewayPlugin` (`channel_id`, `start`, `send_delta`, `send_approval_prompt`, `send_final`).
  - `GatewayHost`: quản lý ánh xạ `(channel_id, external_chat_id) <-> rago_session_id`, throttle/coalesce delta cho nền tảng chat có rate limit (Telegram/Zalo), định tuyến phản hồi HITL approval từ người dùng về `Agent::resume`.
- **`rago-server`**:
  - `axum` REST + SSE (`/v1/runs`, `/v1/runs/{id}/stream`, `/v1/runs/{id}/approve`, `/v1/agents`, `/v1/subjects/{id}/erase`).
  - Multi-tenant auth middleware, `AgentFactory::from_spec` có hot-reload (watcher + `ArcSwap`), OpenAPI tự động (`utoipa`), OpenTelemetry (`tracing-opentelemetry` OTLP), Webhook/gRPC bridge cho external gateway viết bằng bất kỳ ngôn ngữ nào.
- **`rago-tui`**:
  - `ratatui` + `crossterm` theo kiến trúc TEA (Model / Message / Update / View) không block event loop.
  - Hiển thị streaming Markdown mượt, cây tool call & sub-agent song song theo thời gian thực, unified diff viewer trước khi ghi file, status bar (tokens/cost/sandbox/profile), và HITL modal duyệt nhanh `[Y] Allow Once / [A] Allow Session / [N] Deny`.

### Khối 5: Enterprise Module Pack (`rago-enterprise` — Optional)
- `enterprise-routing`: `HybridModelRouter` implement `ModelRouterHook`; định tuyến động giữa `openai` (Cloud) và `openai-compat` (On-Prem) theo tenant policy & data level; chế độ `air_gapped_only = true` khóa cứng mọi host không nằm trong allowlist nội bộ (fail-closed ở tầng router + HTTP client).
- `enterprise-iam`: OIDC / SAML 2.0 / LDAP-AD authenticator; `DocAclRagFilter` implement `RagFilterHook` ép pre-filter quyền phòng ban/chức vụ; Multi-level HITL approval workflow (duyệt nối tiếp nhiều cấp); Department Chargeback & Quota ledger.
- `enterprise-audit`: `TamperEvidentAuditExporter` implement `AuditExporter` tính chuỗi băm `blake3` có công cụ `verify_audit_chain()` kiểm chứng tính toàn vẹn + xuất chuẩn Syslog (RFC 5424) / CEF / OTLP.

### Khối 6: Gov-VN Compliance Pack (`rago-gov-vn` — Optional)
- `gov-vn-compliance` (**Luật AI 134/2025/QH15 & NĐ 142/2026/NĐ-CP**):
  - `AiRiskTier` (`Low`, `Medium`, `High`) trong `AgentSpec`.
  - `High` tự động cưỡng bức HITL bắt buộc cho mọi hành động tác động hệ thống/quyết định và gắn nhãn/watermark nhận diện nội dung do AI tạo lập (cả metadata lẫn văn bản/footer tùy cấu hình).
  - **72h Incident Alert Hook:** Khi xảy ra sự cố nghiêm trọng (rò rỉ dữ liệu Cấp 3+, vượt quyền sandbox, prompt leak nghiêm trọng), sinh `IncidentReport` chuẩn và kích hoạt webhook/email/SIEM cảnh báo đảm bảo SLA báo cáo 72 giờ.
- `gov-vn-data-sec` (**Luật An ninh dữ liệu 39/2026/QH16 & Luật BVDLCN 91/2025/QH15**):
  - Phân cấp **5 mức độ dữ liệu** (`Level1Public` .. `Level5Critical`) + cơ chế **High-Water Mark**: mọi ngữ cảnh tổng hợp tự nâng nhãn lên `max(inputs)`; dữ liệu từ **Cấp 3 trở lên** tự động ép `RouteDecision::OnPremOnly` + yêu cầu mã hóa & phân vùng lưu trữ.
  - **VN PII Pack** (`PiiDetectorPlugin`): CCCD 12 số (validate mã tỉnh 001–096, mã giới tính/thế kỷ), MST (10 số & 10-3 chi nhánh), số BHYT, biển số xe VN, STK ngân hàng nội địa (kèm từ khóa ngữ cảnh tránh false positive).
  - **Right-to-Erasure API:** Xóa không thể khôi phục toàn bộ bản ghi gắn `subject_id` trên `Storage` (messages, memories, checkpoints) + `VectorStore` + ghi nhận chứng thư xóa ẩn danh vào `AuditLog`.
- `gov-vn-docs` (**Hành chính công Việt Nam**):
  - `VnAdminOcrAdapter`: Giao diện adapter gọi OCR tiếng Việt chuyên dụng cho PDF scan dấu đỏ / bảng biểu (tích hợp được với PaddleOCR/VietOCR/service on-prem).
  - Quản lý metadata văn bản quy phạm & công văn: `doc_number` (Số hiệu), `issued_date` (Ngày ban hành), `effective_status` (`Effective` / `Expired` / `Amended`), trích dẫn chuẩn xác `Điều / Khoản / Điểm`.
  - **Strict Grounded Citation Mode:** Xác minh câu trả lời có citation hợp lệ trỏ về chunk đã truy xuất; nếu không có bằng chứng trong nguồn nội bộ → từ chối trả lời bằng thông điệp chuẩn hóa.
  - **VNeID Identity Hook:** Trait mở rộng tích hợp định danh điện tử VNeID (JWT/OIDC claim mapping mức độ 1/2).

---

## 6. Lộ trình Triển khai 6 Milestone (12 Tuần) & Cổng Nghiệm thu

| Milestone | Tuần | Crates chính | Cổng nghiệm thu bắt buộc (Exit Criteria) |
| --- | --- | --- | --- |
| **M1** | 1–2 | `rago-core`, `rago-provider`, `rago-agent`, `rago-macros` | Workspace build sạch (`clippy -D warnings`); unit test xanh với `MockModel` + `wiremock` (Responses API non-stream + SSE + strict schema + error scrub); chạy Agent từ `agent.yaml` stream ra CLI & gọi tool `#[tool]`. |
| **M2** | 3–4 | `rago-guardian`, `rago-security`, `rago-storage` | Vượt qua bộ **25+ red-team tests** (Unicode NFKC/zero-width, Base64/Hex, Canary, N-gram leak, Model Scrubber, PII/secret trên SSE tiếng Việt); restart tiến trình vẫn `resume` đúng HITL từ SQLite. |
| **M3** | 5–6 | `rago-harness`, `rago-mcp`, `rago-skills` | Agent thao tác sửa/test repo thật trong Workspace Jail + Seatbelt/Bubblewrap; symlink escape & env leak bị chặn 100%; kết nối MCP server ngoài (`rmcp`) với `Untrusted` taint; tự nạp `SKILL.md` & ghi `blake3` hash. |
| **M4** | 7–8 | `rago-team`, `rago-workflow`, `rago-knowledge` | Chạy `Team` 3 Agent (4 chế độ + Nested Team) & `Workflow` (`Parallel` + `Loop` + checkpoint resume) từ `AgentSpec`; test xác minh sub-agent không vượt quyền/ngân sách cha; RAG + `RagFilterHook` pre-filter hoạt động. |
| **M5** | 9–10 | `rago-tui`, `rago-gateway-sdk`, `rago-gateway-telegram`, `rago-gateway-zalo` | Cùng 1 `AgentSpec`/`TeamSpec` chạy đồng thời trên TUI (`ratatui` + diff viewer + HITL modal) và 2 external gateway plugins rời ngoài Core, có đầy đủ Guardian + HITL. |
| **M6** | 11–12 | `rago-server`, `rago-enterprise`, `rago-gov-vn`, `PostgresStore`, `DockerSandbox`, `ml-guard` | Biên dịch thành công cả **3 Profile** (`standard`, `enterprise`, `gov-vn`) xác minh binary `standard` không chứa Enterprise/Gov; test Air-Gapped lock, RAG Doc-ACL, `blake3` audit chain verify, Luật AI Risk Tier + Watermark + 72h Alert, 5-level HWM + VN PII + Right-to-Erasure, Strict Grounded. |

---

## 7. Quy trình Vận hành với AI Agent Antigravity

Dự án này đã được cấu hình sẵn hệ thống **Rules, Plugins, Skills, Hooks và MCP Servers** cho Antigravity:

1. **Khởi đầu mỗi Milestone:** Dùng `/plan` hoặc `/goal` kèm câu lệnh gọi skill `rago-milestone-driver` (ví dụ: *"Bắt đầu triển khai Milestone 1 theo docs/DESIGN_PLAN.md và docs/MILESTONE_CHECKLIST.md"*).
2. **Triển khai song song các crate độc lập:** Dùng `/teamwork` khi một milestone có nhiều crate tách biệt (ví dụ M2: `rago-guardian`, `rago-security`, `rago-storage`; M3: `rago-harness`, `rago-mcp`, `rago-skills`; M6: `rago-server`, `rago-enterprise`, `rago-gov-vn`).
3. **Tra cứu API crate mới nhất:** MCP `context7` tự động cung cấp tài liệu mới nhất của `tokio`, `axum`, `sqlx`, `ratatui`, `rmcp`, `ort`, `schemars`, `wiremock`, OpenAI Responses API.
4. **Suy luận kiến trúc phức tạp:** MCP `sequential-thinking` hỗ trợ thiết kế state machine streaming (`GuardedStream`), borrow-checker/lifetime cho trait async, và luồng HITL checkpoint/resume.
5. **Tự động kiểm soát chất lượng:** Workspace `AGENTS.md` + Plugin rules + Lifecycle hooks (`hooks.json`) chặn lệnh nguy hiểm và nhắc chạy `cargo fmt`, `cargo clippy -- -D warnings`, và kiểm tra ma trận feature flags trước khi chốt từng milestone.
