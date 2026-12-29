# Rago SDK — Hướng dẫn Multi-Provider (Anthropic & Gemini), AG-UI (CopilotKit), ACP & Eval Harness

Tài liệu này hướng dẫn tích hợp 4 năng lực mở rộng Đợt 3 của `rago-sdk`:

---

## 1. Native Provider Drivers: Anthropic Claude & Google Gemini (`rago-provider`)

Bật feature flag tương ứng (`provider-anthropic`, `provider-gemini` — đã tự bật sẵn trong profile `enterprise` / `gov-vn`):

### Anthropic Claude (`/v1/messages`)
- Hỗ trợ Prompt Caching (`cache_control: ephemeral`), Extended Thinking (`thinking_delta` → `RunEvent::ThinkingDelta`), Multimodal Image/Document, Tool Use, SSE streaming & error scrubbing.
```rust
use rago::{AnthropicConfig, AnthropicMessagesModel};

let cfg = AnthropicConfig::new(std::env::var("ANTHROPIC_API_KEY")?, "claude-sonnet-4-20250514")
    .with_thinking_budget(2048)
    .with_prompt_caching(true);
let model = AnthropicMessagesModel::new(cfg)?;
```

### Google Gemini (`generateContent`, `streamGenerateContent`, `batchEmbedContents`)
- Truyền khóa API nghiêm ngặt qua header `x-goog-api-key` (tuyệt đối không gắn lên URL query string).
- Hỗ trợ native thinking (`thought: true`), multimodal `inlineData`/`fileData`, function calling, structured JSON output, và `GeminiEmbeddingModel`.
```rust
use rago::{GeminiConfig, GeminiEmbeddingModel, GeminiModel};

let model = GeminiModel::new(
    GeminiConfig::new(std::env::var("GEMINI_API_KEY")?, "gemini-2.5-flash")
        .with_thinking_budget(1024),
)?;
let embedder = GeminiEmbeddingModel::new(std::env::var("GEMINI_API_KEY")?, "gemini-embedding-001")?
    .with_dimensions(768);
```
Hoặc cấu hình trực tiếp trong `agent.yaml` với `provider: anthropic` / `provider: gemini` để `ProviderRegistry::new()` tự resolve từ `ANTHROPIC_API_KEY` / `GEMINI_API_KEY`.

---

## 2. AG-UI 1.0 Protocol (`rago-agui`) — Tương thích CopilotKit & Flutter

`rago-agui` được thiết kế theo **kiến trúc mở 2 tầng** (tương tự Agno `AGUI` & PydanticAI `AGUIAdapter`) — hoàn toàn **không khóa cứng `agent_id` hay ép dùng `rago-server`**:

### Tầng 1: Nhúng trực tiếp `AgUiAdapter` vào bất kỳ ứng dụng nào (không cần `rago-server`)
Bọc bất kỳ `Arc<dyn Member>` nào (`Agent` đơn, `Team` đa agent, `Nested Team`) hoặc viết `AgUiTargetResolver` khởi tạo Agent động theo từng request:
```rust
use std::sync::Arc;
use rago::{AgUiAdapter, RunAgentInput, RunContext};

// Bọc 1 Agent hoặc 1 Team trực tiếp:
let adapter = AgUiAdapter::for_member(my_agent_or_team);
let agui_stream = adapter.run_stream(RunContext::new(), run_agent_input).await?;
```

### Tầng 2: Gắn lên `rago-server` (`POST /v1/ag-ui` — Dynamic Routing)
- Endpoint động **`POST /v1/ag-ui`** (kèm alias tùy chọn `POST /v1/ag-ui/{target_id}`):
  - Nếu dùng `AppState::with_agui_adapter(custom_adapter)`: server ủy quyền 100% cho `AgUiAdapter` / `AgUiTargetResolver` của bạn.
  - Nếu dùng mặc định (`AgentRegistry`): tự resolve động theo thứ tự `forwardedProps.agentId` → `X-Rago-Agent-Id` → `?agent_id=` → `default_agent_id`.
- **Kết nối từ CopilotKit (React / Next.js):**
  ```tsx
  <CopilotKit runtimeUrl="http://localhost:8080/v1/ag-ui">
    <CopilotSidebar />
  </CopilotKit>
  ```
- **Sự kiện hỗ trợ:** `RUN_STARTED`, `STATE_SNAPSHOT`, `STATE_DELTA` (RFC 6902 JSON Patch via `compute_json_patch`), `THINKING_*`, `TEXT_MESSAGE_*`, `TOOL_CALL_*`, `STEP_STARTED`/`STEP_FINISHED` (Team sub-agents), `CUSTOM` (`rago.hitl_approval`, `rago.citations`, `rago.classification`, `rago.ui_card`), `RUN_FINISHED`, `RUN_ERROR`.

---

## 3. Agent Client Protocol (`rago-acp`) — Kết nối IDE & External CLI Agents

- **`AcpServer`:** Biến bất kỳ `Agent` hay `Team` nào của Rago thành ACP Agent chuẩn JSON-RPC 2.0 over stdio cho **Zed, JetBrains, VS Code**:
  ```rust
  let server = rago::AcpServer::new(my_agent);
  server.serve_io(tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout()).await?;
  ```
- **`AcpClient`:** Điều phối các external CLI coding agent (`agy acp`, `claude-agent-acp`, `pi-acp`) từ app Desktop (như **GovAgent Studio**) với **environment scrubbing (`env_clear()` + allowlist)** và callback phê duyệt `PermissionHandler` cho `session/request_permission`.

---

## 4. Model-Agnostic Evaluation & Benchmark Harness (`rago-eval`)

Chạy kiểm định tự động trong CI trước mỗi bản release:
- **Retrieval (`evaluate_retrieval` — 0 LLM):** đo `Recall@K`, `Precision@K`, `MRR`, `NDCG@K`, `HitRate@K` trên `KnowledgeEngine`.
- **Bảo mật & Trích dẫn (`evaluate_acl_leakage`, `evaluate_citation_grounding` — 0 LLM):** chứng minh `acl_leak_rate == 0.0` trên cả Hybrid RAG lẫn Graph KB và tỷ lệ trích dẫn hợp lệ.
- **Pluggable Judges:** `ExactMatchJudge`, `KeywordRubricJudge` *(0 LLM)*, và `LlmRubricJudge(Arc<dyn Model>, rubric)` *(tự chọn model chấm điểm)*.
- **CI Gate & Báo cáo:** `EvalReport::build(..., &QualityGate::default())` xuất JSON và bảng Markdown (`render_markdown_report()`).

Chạy demo offline tổng hợp toàn bộ Đợt 3:
```bash
cargo run -p rago-examples --bin p3_ecosystem_agui_acp_eval_demo
```
