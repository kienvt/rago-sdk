# Rago SDK — Hướng dẫn Sử dụng (Usage Guide)

Tài liệu này hướng dẫn cách sử dụng Rago SDK cho 4 kịch bản chính:
1. [Nhúng Pure Headless SDK vào ứng dụng Rust](#1-sử-dụng-rago-như-pure-headless-rust-sdk)
2. [Sử dụng Coding-Agent CLI & TUI (`apps/rago-cli`)](#2-sử-dụng-coding-agent-cli--tui-appsrago-cli)
3. [Tích hợp Multi-Agent, StateGraph, Pre-Filtered RAG & External Gateways](#3-multi-agent-stategraph-rag--external-gateways)
4. [Kích hoạt Enterprise & Gov-VN Compliance (Dual Toggle)](#4-kích-hoạt-enterprise--gov-vn-compliance-packs)

---

## 1. Sử dụng `rago` như Pure Headless Rust SDK

### 1.1 Khai báo Dependency theo Profile
Thêm vào `Cargo.toml` của dự án của bạn:

```toml
# 1) Profile Standard (Pure Headless — nhẹ nhất, 0 TUI / 0 Enterprise / 0 Gov-VN)
rago = { git = "https://github.com/kienvt/rago-sdk.git", default-features = false, features = ["standard"] }

# 2) Thêm driver OpenAI-compatible (Ollama / vLLM / OpenRouter / Azure)
rago = { git = "https://github.com/kienvt/rago-sdk.git", default-features = false, features = ["standard", "provider-openai-compat"] }

# 3) Profile Enterprise (Hybrid/Air-Gap, Postgres, PgVector, Qdrant, DockerSandbox, IAM, blake3 Audit)
rago = { git = "https://github.com/kienvt/rago-sdk.git", default-features = false, features = ["enterprise"] }

# 4) Profile Gov-VN (Tuân thủ Luật AI 134/2025, Luật ANDL 39/2026, Luật BVDLCN 91/2025, VN Admin Docs)
rago = { git = "https://github.com/kienvt/rago-sdk.git", default-features = false, features = ["gov-vn"] }
```

### 1.2 Viết Tool bằng `#[rago::tool]` và chạy Streaming Agent
```rust
use std::sync::Arc;
use futures::StreamExt;
use rago::{
    Agent, AgentFactory, HookRegistry, Member, ProviderRegistry, RagoError, RunContext,
    RunEvent, RunInput, ToolRegistry,
};

/// Tra cứu tỷ giá tham khảo theo mã tiền tệ.
#[rago::tool(capability = "network", taint = "untrusted")]
async fn get_fx_rate(_ctx: &RunContext, currency: String) -> Result<String, RagoError> {
    Ok(format!("1 {currency} = 25,400 VND"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let spec = rago::AgentSpec::from_yaml_file("configs/agent.example.yaml")?;
    let providers = ProviderRegistry::new();

    let mut tools = ToolRegistry::new();
    tools.register(GetFxRateTool);

    let agent = AgentFactory::from_spec(spec, &providers, tools, HookRegistry::new())?;
    let mut stream = agent
        .run_stream(RunContext::new(), RunInput::new("Tỷ giá USD hiện tại là bao nhiêu?"))
        .await?;

    while let Some(evt) = stream.next().await {
        if let RunEvent::TextDelta { text } = evt? {
            print!("{text}");
        }
    }
    println!();
    Ok(())
}
```

### 1.3 Gắn Guardian, PolicyGate (`Deny > Ask > Allow`) & HITL Pause/Resume bền vững
```rust
use std::sync::Arc;
use rago::{
    Agent, ApprovalDecision, AuditSink, NoOpAuditExporter, PolicyGate, RagoError,
    RunContext, RunInput, SecurityGuard, SqliteStore, Storage,
};

let store = Arc::new(SqliteStore::connect_file(".rago/agent.db").await?);
let gate = PolicyGate::from_toml_file("configs/policy.example.toml")?;
let security = SecurityGuard::new(
    gate,
    AuditSink::new(Some(store.clone() as Arc<dyn Storage>), Arc::new(NoOpAuditExporter)),
);

let agent = agent.with_security(security).with_storage(store);

match agent.run(RunContext::new(), RunInput::new("Sửa file Cargo.toml")).await {
    Ok(out) => println!("{}", out.text),
    Err(RagoError::ApprovalRequired { checkpoint_id }) => {
        // Có thể restart tiến trình mới hoàn toàn, checkpoint vẫn lưu trong SQLite/Postgres!
        let resumed = agent
            .resume_with_feedback(
                RunContext::new(),
                &checkpoint_id,
                ApprovalDecision::ApproveOnce,
                None,
            )
            .await?;
        println!("{}", resumed.text);
    }
    Err(e) => return Err(e.into()),
}
```

### 1.4 Các tính năng Reusable SDK (Đợt 1): Auto Multi-Turn Recall, Long-Term Memory, Middleware, Fallback & Summarization
```rust
use std::sync::Arc;
use rago::{
    Agent, AgentMiddleware, FallbackModel, HookRegistry, LlmSummarizationCompactor,
    OpenAiCompatConfig, OpenAiCompatEmbeddingModel, RunContext, RunInput, SqliteStore,
    Storage, ToolRegistry, memory_tools,
};

// 1) Fallback Chain (Primary -> Backup On-Prem khi gặp 429/503/timeout)
let resilient = Arc::new(FallbackModel::new(vec![primary_model, backup_onprem_model])?);

// 2) On-Prem Embeddings (vLLM / Ollama / HuggingFace TEI bge-m3-vi)
let embedder = OpenAiCompatEmbeddingModel::new(
    OpenAiCompatConfig::new("http://10.10.8.20:8081/v1", "bge-m3-vi"),
)?.with_dimensions(1024);

// 3) Long-Term Memory tools + Auto Multi-Turn Session Recall + LLM Summarization Compactor
let store: Arc<dyn Storage> = Arc::new(SqliteStore::connect_file(".rago/agent.db").await?);
let mut tools = ToolRegistry::new();
for t in memory_tools(Arc::clone(&store), "gov-assistant") {
    tools.register_arc(t);
}

let agent = Agent::new(spec, resilient, tools, HookRegistry::new().with_middleware(my_mw))
    .with_storage(Arc::clone(&store))
    .with_session_history_limit(40) // tự nạp 40 tin nhắn gần nhất khi input.history rỗng
    .with_async_compactor(Arc::new(LlmSummarizationCompactor::new(fast_model, 16_000, 10)));

// 4) Multimodal input (Ảnh + Văn bản)
let input = RunInput::new("Tóm tắt nội dung ảnh công văn này")
    .with_image_base64(png_base64, "image/png");
let out = agent.run(RunContext::new().with_session_id("sess-1"), input).await?;
```
Chạy thử trực tiếp ví dụ offline đầy đủ:
```bash
cargo run -p rago-examples --bin p1_sdk_upgrade_demo
```

---

## 2. Sử dụng Coding-Agent CLI & TUI (`apps/rago-cli`)

`apps/rago-cli` là ứng dụng **Standalone Coding-Agent Harness** nằm tách biệt hoàn toàn khỏi lõi SDK.

### 2.1 Cài đặt & Khởi chạy
```bash
# Cài lệnh `rago` vào ~/.cargo/bin
cargo install --path apps/rago-cli

# Kiểm tra sức khỏe môi trường (API key, OS Sandbox, config layers)
rago doctor
rago debug-config
```

### 2.2 Kết nối các nhà cung cấp LLM
| Nhà cung cấp | Lệnh chạy nhanh |
| --- | --- |
| **OpenAI** (`/v1/responses`) | `export OPENAI_API_KEY="sk-..." && rago --model gpt-4o-mini` |
| **Ollama (Local)** | `rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b` |
| **LM Studio (Local)** | `rago --provider openai-compat --base-url http://localhost:1234/v1 --model <model_id>` |
| **OpenRouter** | `export OPENROUTER_API_KEY="sk-or-..." && rago --provider openai-compat --base-url https://openrouter.ai/api/v1 --api-key-env OPENROUTER_API_KEY --model anthropic/claude-sonnet-4` |
| **DeepSeek** | `export DEEPSEEK_API_KEY="sk-..." && rago --provider openai-compat --base-url https://api.deepseek.com/v1 --api-key-env DEEPSEEK_API_KEY --model deepseek-chat` |
| **vLLM / SGLang On-Prem** | `rago --provider openai-compat --base-url https://vllm.internal.corp/v1 --model Qwen/Qwen2.5-72B-Instruct` |
| **Chạy 1 lượt Headless** | `rago --model gpt-4o-mini run "Tìm và sửa cảnh báo clippy trong repo"` |
| **Offline Demo (không cần key)** | `rago --mock` hoặc `rago --demo-headless` |

### 2.3 Cấu hình Phân tầng 4 Lớp (`config.toml`)
Thứ tự ưu tiên tăng dần (sau ghi đè trước):
1. Built-in defaults
2. `~/.rago/config.toml` (Global user config)
3. `.rago/config.toml` (Project shared config — commit vào git)
4. `.rago/config.local.toml` (Local developer override — nằm trong `.gitignore`)
5. Biến môi trường (`RAGO_PROVIDER`, `RAGO_MODEL`, `RAGO_BASE_URL`, `RAGO_API_KEY_ENV`, `RAGO_MODE`, `RAGO_SANDBOX`) & CLI flags (`--provider`, `--model`, `--base-url`, `--api-key-env`).

Ví dụ `~/.rago/config.toml` (tuyệt đối chỉ lưu tên biến môi trường trong `api_key_env`, không bao giờ lưu API key thô):
```toml
[model]
provider = "openai"
model_id = "gpt-4o-mini"
reasoning_effort = "medium"
output_style = "concise"

[[model.profiles]]
provider = "openai-compat"
model_id = "qwen2.5-coder:14b"
label = "Local Ollama"
base_url = "http://localhost:11434/v1"

[[model.profiles]]
provider = "openai-compat"
model_id = "deepseek-chat"
label = "DeepSeek Cloud"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"

[modes]
workflow_mode = "build"          # plan | build | review | ask
approval_policy = "on_request"   # on_request | auto_edit | dont_ask | never
sandbox_mode = "workspace_write" # read_only | workspace_write | full_access
network_access = false

[ui]
theme = "dark"
editor_keymap = "emacs"          # emacs | vim
```

### 2.4 Phím tắt & Slash Commands chính trong TUI (49 lệnh + Custom TOML)
- **Đổi Mode nhanh:** `Shift+Tab` (xoay `BUILD` / `PLAN` / `REVIEW` / `ASK`), `Tab` (đổi focus panel), `Esc Esc` (mở Rewind rollback cả messages lẫn file snapshot trên disk).
- **Đính kèm & Shell:** `@path/to/file.rs#L10-L45` (đính kèm đúng khoảng dòng tiết kiệm token), `!git status` (chạy shell trực tiếp trong OS Sandbox).
- **HITL Modal:** `[Y]` Allow Once · `[A]` Allow Session · `[N]` Deny · `[E]` Deny + Feedback (gửi góp ý trực tiếp cho AI sửa phương án).
- **Lệnh hay dùng:**
  - Phiên & Rollback: `/new`, `/clear`, `/sessions`, `/resume`, `/fork`, `/rewind`, `/undo`, `/redo`, `/export`, `/quit`
  - Ngữ cảnh & Token: `/context`, `/compact`, `/cost`, `/usage`, `/btw <câu hỏi phụ>`, `/add-dir <dir>`
  - Model & Provider: `/model`, `/model add <provider> <model> [base_url] [api_key_env]`, `/connect`, `/effort`, `/fast`, `/output-style`
  - Bảo mật & Chế độ: `/mode`, `/plan`, `/build`, `/permissions`, `/sandbox`, `/taint`, `/budget`, `/audit`
  - Cấu hình & Chẩn đoán: `/config`, `/debug-config`, `/doctor`, `/theme`, `/vim`, `/diff`, `/review`, `/security-review`, `/todos`, `/init`, `/memory`, `/mcp`, `/skills`
- **Custom Slash Commands:** tạo file `.rago/commands/<ten-lenh>.toml`:
  ```toml
  description = "Review bảo mật nhanh cho git diff hiện tại"
  prompt = "Hãy đọc diff hiện tại và kiểm tra lỗi unwrap/panic, path traversal, và rò rỉ PII."
  ```

---

## 3. Multi-Agent, StateGraph, RAG & External Gateways

### 3.1 Multi-Agent (`rago-team`) & Cyclic `StateGraph<S>` (`rago-workflow`)
- **`Team`:** hỗ trợ 4 chế độ (`Coordinate`, `Route`, `Broadcast`, `Tasks` DAG), **Nested Team**, **Least-Privilege Inheritance** (`parent_caps ∩ child_caps`), **Budget Inheritance**, `DelegateToMemberTool`, `HandoffTool` + `SwarmRunner`, và `SharedTaskBoard`.
- **`StateGraphBuilder<S>`:** xây dựng đồ thị chu trình (Supervisor → Coder → Reviewer → quay lại Coder nếu chưa đạt), tự lưu checkpoint sau mỗi node vào `Storage`, và hỗ trợ **Time-Travel Forking** (`fork_from_checkpoint`).
- Xem mã nguồn chạy thử đầy đủ tại [examples/m4_team_workflow_demo.rs](../examples/m4_team_workflow_demo.rs) và [examples/src/bin/m4_autonomy_demo.rs](../examples/src/bin/m4_autonomy_demo.rs).

### 3.2 Model-Agnostic Hybrid RAG, Document TOC & Dual-Layer Graph KB (`rago-knowledge`)
- **`KnowledgeEngine`** hỗ trợ từ chế độ **Zero-Model** (`KnowledgeEngine::zero_model_sqlite` — không cần Embedding/LLM) đến **Hybrid Local-First** (`KnowledgeEngine::hybrid_sqlite` — FTS5 + Vector BLOB + RRF + Parent Expansion) và **Enterprise GraphRAG** (`PgVectorStore`/`QdrantStore` + `PostgresGraphStore` + `HttpReranker`).
- **6 Common Chunkers:** `FixedWindowChunker`, `RecursiveTextChunker`, `StructuralTocChunker`, `ParentChildChunker`, `AtomicBlockChunker`, `SemanticChunker`/`ContextualChunker` cùng `blake3` incremental sync.
- **TOC & Dual-Layer Graph KB:** `CompositeTocExtractor` (VN Legal `Phần/Chương/Mục/Điều/Khoản`, Markdown, Numbered, HTML), `CrossDocCitationExtractor` (tự tạo & tự nối `StubTarget` cho `IMPLEMENTS`/`AMENDS`/`REPLACES`), ACL-aware K-hop traversal & 4 Agentic Tools (`knowledge_tools(engine)`).
- Xem cẩm nang chi tiết tại [docs/KNOWLEDGE_AND_GRAPH_GUIDE.md](KNOWLEDGE_AND_GRAPH_GUIDE.md) và ví dụ offline tại [examples/p2_hybrid_graph_rag_demo.rs](../examples/p2_hybrid_graph_rag_demo.rs).

### 3.3 External Chat Gateways (`rago-gateway-sdk` + `plugins-examples/`)
- Core SDK không phụ thuộc Telegram/Zalo. Implement trait `GatewayPlugin` trong crate ngoài và chạy qua `GatewayHost`:
  - [plugins-examples/rago-gateway-telegram](../plugins-examples/rago-gateway-telegram/src/lib.rs) (Inline Keyboard HITL + 4096-char split + 429 retry).
  - [plugins-examples/rago-gateway-zalo](../plugins-examples/rago-gateway-zalo/src/lib.rs) (Zalo OA v3 + SHA-256 MAC verify + button template HITL + 2000-char split).
  - Demo đa kênh: `cargo run -p rago-examples --bin m5_gateway_host_demo`.

---

## 4. Kích hoạt Enterprise & Gov-VN Compliance Packs

Mọi tính năng Enterprise và Gov-VN đều có **2 lớp công tắc (Dual Toggle)**:
1. **Compile-time:** bật Cargo feature (`enterprise`, `gov-vn`, hoặc từng feature lẻ `enterprise-routing`, `enterprise-iam`, `enterprise-audit`, `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs`).
2. **Runtime:** bật/tắt bằng cờ `enabled` trong struct cấu hình hoặc file `platform.toml` — khi `enabled = false`, hook rơi về `NoOp` ngay lập tức.

### Bảng ánh xạ Hook & Pháp quy
| Feature Flag | Struct / Hook chính | Chức năng |
| --- | --- | --- |
| `enterprise-routing` | `HybridModelRouter` (`ModelRouterHook`) | Định tuyến Cloud/On-Prem theo tenant & cấp dữ liệu; khóa cứng `air_gapped_only` (fail-closed) |
| `enterprise-iam` | `OidcAuthenticator`, `SamlAssertionMapper`, `LdapGroupMapper`, `DocAclRagFilter`, `MultiLevelHitlChain`, `DepartmentQuotaLedger` | Xác thực định danh, lọc tài liệu RAG theo phòng ban/mức mật, duyệt HITL nhiều cấp, hạn mức phòng ban |
| `enterprise-audit` | `TamperEvidentAuditExporter`, `verify_audit_chain`, `format_syslog_rfc5424`, `format_cef`, `format_otlp_log_json` | Chuỗi băm `blake3` chống sửa/xóa log + xuất SIEM chuẩn công nghiệp |
| `gov-vn-compliance` | `AiLawComplianceHook`, `WebhookIncidentSink` | **Luật AI 134/2025/QH15 & NĐ 142/2026**: `AiRiskTier::High` tự ép HITL, AI Watermark, cảnh báo sự cố SLA 72 giờ |
| `gov-vn-data-sec` | `SovereignDataRouter`, `HighWaterMarkTracker`, `VnPiiDetectorPlugin`, `RightToErasureService` | **Luật ANDL 39/2026** (5 cấp + High-Water Mark ép Cấp 3+ On-Prem) & **Luật BVDLCN 91/2025** (VN PII Pack 6 loại + Right-to-Erasure DB & VectorStore) |
| `gov-vn-docs` | `VnAdminDocsRagFilter`, `HttpVnOcrAdapter`, `StrictGroundedGuard`, `JwtVNeIdVerifier` | OCR PDF dấu đỏ/bảng biểu, lọc văn bản còn hiệu lực (`Effective`), từ chối khi thiếu căn cứ nội bộ, xác thực VNeID |

Chạy thử toàn bộ 7 kịch bản Enterprise & Gov-VN ngay trên máy:
```bash
cargo run -p rago-examples --features gov-vn --bin m6_enterprise_gov_demo
```
