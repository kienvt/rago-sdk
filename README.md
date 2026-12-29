# Rago SDK (Rust)

**Rago SDK** là một AI Agent & Multi-Agent SDK viết bằng **Rust (edition 2024)** theo kiến trúc **Microkernel + Zero-Overhead Extension Hooks**, được thiết kế đồng thời cho:
- **Lightweight Headless SDK & Coding-Agent CLI (`standard`)**: nhẹ, nhanh, tiết kiệm token, 0 phụ thuộc TUI/Chat/Enterprise/Gov-VN trong lõi SDK.
- **Enterprise Hybrid Cloud/On-Prem Platform (`enterprise`)**: `rago-server`, PostgreSQL + `pgvector`/Qdrant gRPC, `DockerSandbox`, Hybrid/Air-Gapped Router, OIDC/SAML/LDAP, RAG Doc-ACL, Multi-Level HITL, chuỗi log chống giả mạo `blake3` + SIEM (Syslog/CEF/OTLP).
- **Vietnam Government Sovereign Compliance (`gov-vn`)**: tuân thủ **Luật Trí tuệ nhân tạo 134/2025/QH15 & NĐ 142/2026/NĐ-CP**, **Luật An ninh dữ liệu 39/2026/QH16**, **Luật Bảo vệ dữ liệu cá nhân 91/2025/QH15**, và **Hành chính công Việt Nam** (OCR dấu đỏ/bảng biểu, Strict Grounded Citation, VNeID).

---

## Kiến trúc 3 Tầng Tách Bạch

```mermaid
flowchart TB
    subgraph L1["Layer 1: Pure Headless Rago SDK (Root Workspace)"]
        CORE["rago-core (Traits, RunEvent, AgentSpec, 5 NoOp Extension Hooks)"]
        PROV["rago-provider (OpenAI /v1/responses + openai-compat vLLM/Ollama/Azure)"]
        GUARD["rago-guardian (Ingress NFKC/Injection/ML + MaskVault zeroize + GuardedStream SSE)"]
        SEC["rago-security (PolicyGate Deny>Ask>Allow, Taint, Budget, CircuitBreaker)"]
        STOR["rago-storage (InMemory, SQLite WAL, Postgres)"]
        HARN["rago-harness (WorkspaceJail, PTY/killpg, tree-sitter-bash, Seatbelt/Bwrap/Docker)"]
        AGENT["rago-agent + rago-team (Autonomy/Swarm/DAG) + rago-workflow (StateGraph) + rago-knowledge (Pre-Filtered RAG)"]
        EXT["rago-mcp (rmcp) + rago-skills (SKILL.md blake3) + rago-gateway-sdk"]
        CORE --> PROV & GUARD & SEC & STOR & HARN --> AGENT --> EXT
    end

    subgraph L2["Layer 2: Standalone Coding-Agent Harness App (apps/rago-cli)"]
        CLI["rago CLI & TUI (ratatui, 6 Mode Axes, 49 Slash Commands, 4-Layer config.toml, @file#L, !shell, HITL, Rewind)"]
    end

    subgraph L3["Layer 3: External Platform & Compliance Packs"]
        SRV["rago-server (axum REST/SSE, utoipa OpenAPI, ArcSwap Hot-Reload, OTLP, Webhook Bridge)"]
        ENT["rago-enterprise (Hybrid/Air-Gap, OIDC/SAML/LDAP, Doc-ACL, Multi-HITL, blake3 Audit/SIEM)"]
        GOV["rago-gov-vn (Luật AI 134/2025, Luật ANDL 39/2026 HWM, Luật BVDLCN 91/2025 PII+Erasure, VN Admin Docs)"]
        GW["plugins-examples/rago-gateway-{telegram,zalo} (Standalone ngoài Core)"]
    end

    CLI --> L1
    SRV --> L1
    ENT -. "5 Hook Traits + Dual Toggle" .-> CORE
    GOV -. "5 Hook Traits + Dual Toggle" .-> CORE
    GW --> EXT
```

### 4 Bất biến Kiến trúc
1. **Microkernel + Zero-Overhead Hooks:** `rago-core` không phụ thuộc bất kỳ crate workspace nào. Toàn bộ Enterprise & Gov-VN gắn qua 5 trait có sẵn bản `NoOp` (`ModelRouterHook`, `RagFilterHook`, `ComplianceHook`, `AuditExporter`, `PiiDetectorPlugin`) và kiểm soát kép **Cargo feature flag + `platform.toml` runtime toggle**. Profile `standard` **không link** `ratatui`, `crossterm`, Telegram/Zalo, `rago-enterprise`, `rago-gov-vn`, `rago-server`, `bollard` hay `ort`.
2. **Transport-Agnostic Core & Decoupled Gateways:** Core không bao giờ import SDK Telegram/Zalo/Slack/Teams. Mọi kênh chat sống tách biệt tại `plugins-examples/rago-gateway-*` qua `rago-gateway-sdk` hoặc kết nối qua Webhook Bridge của `rago-server`.
3. **Security & Guardian by Design:** Mọi input/output (kể cả SSE streaming tiếng Việt/emoji) đi qua `rago-guardian` (`MaskVault` bọc `zeroize`, holdback tôn trọng ranh giới UTF-8, `CanaryGuard`, `NgramLeakGuard`, `ModelIdentityScrubber`); mọi tool đi qua `PolicyGate` (`Deny > Ask > Allow`), `TaintTracker`, `BudgetTracker`, `CircuitBreaker`, `WorkspaceJail`, và OS Sandbox.
4. **Provider-Agnostic, OpenAI-First, Sovereign-Ready:** Mặc định OpenAI Responses API (`/v1/responses` + `/v1/embeddings`) và hỗ trợ trọn vẹn `openai-compat` (Ollama, vLLM, SGLang, LM Studio, OpenRouter, DeepSeek, LiteLLM, Azure) cho Hybrid & 100% Air-Gapped.

---

## Ma trận 3 Profile Biên dịch (`crates/rago`)

| Profile | Cargo Feature | Bao gồm | Phù hợp cho |
| --- | --- | --- | --- |
| **Standard** *(mặc định)* | `standard` | `core`, `macros`, `provider-openai`, `guardian`, `security`, `sqlite`, `harness`, `mcp`, `skills`, `team`, `workflow`, `knowledge`, `gateway-sdk` (**0 TUI/Server/Enterprise/Gov**) | Nhúng SDK nhẹ vào ứng dụng Rust, bot, tool tự động hóa |
| **Enterprise** | `enterprise` | `standard` + `provider-openai-compat`, `provider-anthropic`, `provider-gemini`, `agui`, `acp`, `eval`, `postgres`, `pgvector`, `qdrant`, `opensearch`, `milvus`, `neo4j`, `docker-sandbox`, `enterprise-routing`, `enterprise-iam`, `enterprise-audit` | Nền tảng AI doanh nghiệp đa tenant, Hybrid Cloud/On-Prem, SIEM |
| **Gov-VN** | `gov-vn` | `enterprise` + `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs` | Cơ quan Nhà nước, tổ chức tài chính/y tế tuân thủ pháp luật Việt Nam & Air-Gapped |

Các feature mở rộng độc lập khác: `server` (`rago-server`), `ml-guard` (`ort` `load-dynamic` + `tokenizers 1.0`), `enterprise-routing`, `enterprise-iam`, `enterprise-audit`, `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs`.

---

## Quick Start

### Yêu cầu môi trường
- Rust toolchain `>= 1.85` (khuyến nghị bản mới nhất hỗ trợ Edition 2024; cài nhanh qua `./scripts/bootstrap_dev_env.sh`).

### 1. Chạy thử Coding-Agent CLI (`apps/rago-cli`) với LLM thật
```bash
# Cài binary `rago` (hoặc dùng trực tiếp cargo run)
cargo install --path apps/rago-cli

# Chạy lần đầu (tự mở Provider Setup Wizard & Workspace Trust Gate):
rago

# Mở lại màn hình Setup Provider hoặc Khởi tạo Dự án bất cứ lúc nào:
rago setup
rago init

# Hoặc truyền trực tiếp provider/model qua CLI flags:
export OPENAI_API_KEY="sk-..."
rago --model gpt-4o-mini

# Dùng Ollama local (miễn phí, không cần API key):
rago --provider openai-compat --base-url http://localhost:11434/v1 --model qwen2.5-coder:14b

# Chạy 1 câu hỏi headless streaming + gọi workspace tools:
rago --model gpt-4o-mini run "Giải thích cấu trúc Cargo workspace của repo này"
```
👉 Xem hướng dẫn chi tiết toàn bộ màn hình Setup, Init, 6 trục Mode và 50 Slash Commands tại **[docs/CLI_GUIDE.md](docs/CLI_GUIDE.md)**.

### 2. Khởi chạy AI Platform Control Plane (`rago-server`)
```bash
# Chạy với profile Gov-VN (REST/SSE + OpenAPI /openapi.json + Hot-Reload + Right-to-Erasure)
cargo run -p rago-server --features gov-vn -- configs/platform.gov-vn.toml
```

### 3. Chạy các Ví dụ Minh họa (`examples/` — không cần API key)
```bash
cargo run -p rago-examples --bin m1_cli_demo -- --config configs/agent.example.yaml --mock
cargo run -p rago-examples --bin m2_guardian_demo
cargo run -p rago-examples --bin m2_hitl_resume_demo -- --demo-all
cargo run -p rago-examples --bin m3_harness_sandbox_demo
cargo run -p rago-examples --bin m3_mcp_skills_demo
cargo run -p rago-examples --bin m4_team_workflow_demo
cargo run -p rago-examples --bin m4_autonomy_demo
cargo run -p rago-examples --bin m4_rag_knowledge_demo
cargo run -p rago-examples --bin m5_gateway_host_demo
cargo run -p rago-examples --features gov-vn --bin m6_enterprise_gov_demo
cargo run -p rago-examples --bin p1_sdk_upgrade_demo
cargo run -p rago-examples --bin p2_hybrid_graph_rag_demo
cargo run -p rago-examples --bin p3_ecosystem_agui_acp_eval_demo
```

### 4. Kiểm định Toàn bộ Workspace (224 tests + 3 Profiles)
```bash
./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m6
```

---

## Cấu trúc Thư mục

| Đường dẫn | Mô tả |
| --- | --- |
| `crates/rago` | Facade crate thống nhất với 3 profile `standard` / `enterprise` / `gov-vn` |
| `crates/rago-core` | Microkernel traits, Multimodal `ContentPart`, `RunEvent` (`ThinkingDelta`/`ToolProgress`), `MemoryRecord`, `AgentMiddleware` & 5 `NoOp` Extension Hooks |
| `crates/rago-macros` | Proc-macro `#[tool]` tự sinh `Tool` + strict JSON Schema (`schemars`) |
| `crates/rago-provider` | Drivers `openai`, `openai-compat`, `anthropic` (Claude Messages + Prompt Caching + Thinking), `gemini` (Generate/Stream/Embeddings via header auth), `FallbackModel`, retry & error scrubber |
| `crates/rago-guardian` | Ingress/Egress defense, `MaskVault` (`zeroize`), `GuardedStream` SSE, `MlInjectionGuard` (`ort`) |
| `crates/rago-security` | `PolicyGate` TOML, `TaintTracker`, `BudgetTracker`, `CircuitBreaker`, `AuditSink` |
| `crates/rago-storage` | `InMemoryStore`, `SqliteStore` (WAL), `PostgresStore` + auto migrations |
| `crates/rago-harness` | 8 workspace tools, `WorkspaceJail`, `tree-sitter-bash`, `Seatbelt`/`Bubblewrap`/`Docker` |
| `crates/rago-mcp` | Official `rmcp` client (`stdio` auto-restart + Streamable HTTP + OAuth 2.0) & `KbMcpServer` JSON-RPC bridge (+ outbound PII masking) |
| `crates/rago-skills` | `SKILL.md` Progressive Disclosure + `blake3` hash audit + namespace isolation |
| `crates/rago-agent` | Runtime loop, auto multi-turn session recall, `AgentMiddleware`, `LlmSummarizationCompactor`, `SaveMemoryTool`/`RecallMemoryTool`, parallel tools, HITL pause/resume |
| `crates/rago-team` | `Team` (4 modes + Nested Team), Dynamic Autonomy (Supervisor, Swarm Handoff, SharedTaskBoard) |
| `crates/rago-workflow` | `Workflow` DAG + Cyclic `StateGraph<S>` có durable checkpoint & time-travel forking |
| `crates/rago-knowledge` | Model-agnostic Hybrid RAG (`SqliteHybridStore`, `InMemory`, `PgVector`, `Qdrant` gRPC, `OpenSearch`/ES, `Milvus` v2), TOC Extractor (0 LLM), 6 Chunkers, Dual-Layer Graph KB (`InMemory`, `SQLite CTE`, `Postgres CTE`, `Neo4j` Cypher), 4 Agentic Tools |
| `crates/rago-gateway-sdk` | `GatewayPlugin`, `GatewayHost`, UTF-8 fence-aware chunker, coalescer, rate limit & anti-spoofing |
| `crates/rago-agui` | Open **AG-UI 1.0 Protocol** adapter (CopilotKit/Flutter compatible, `AgUiAdapter<dyn Member>`, `AgUiTargetResolver`, RFC 6902 `STATE_DELTA`, HITL & Citations) |
| `crates/rago-acp` | **Agent Client Protocol (ACP)** JSON-RPC 2.0 stdio `AcpServer` (Zed/JetBrains) & `AcpClient` (supervise `agy acp` / `claude-agent-acp` with env scrubbing & permission callbacks) |
| `crates/rago-eval` | Model-agnostic Evaluation Harness (`Recall@K`, `MRR`, `NDCG`, `AclLeakageProbe`, `CitationGrounding`, `LlmRubricJudge`, CI `QualityGate` Markdown/JSON) |
| `crates/rago-enterprise` | `enterprise-routing`, `enterprise-iam`, `enterprise-audit` (Dual Toggle) |
| `crates/rago-gov-vn` | `gov-vn-compliance`, `gov-vn-data-sec`, `gov-vn-docs` (Dual Toggle) |
| `crates/rago-server` | `axum 0.8` REST/SSE Control Plane (`POST /v1/ag-ui` CopilotKit SSE, `/cancel`, `/sessions/{id}/messages`, `/knowledge/{ingest,docs/{id}/toc,search,graph/query}`, TTL eviction), `utoipa` OpenAPI, `ArcSwap` hot-reload, OTLP, Webhook Bridge |
| `apps/rago-cli` | Standalone Coding-Agent CLI & TUI Harness (`rago`) tách rời hoàn toàn khỏi SDK lõi |
| `plugins-examples/` | External Gateway Plugins mẫu độc lập (`rago-gateway-telegram`, `rago-gateway-zalo`) |
| `configs/` | Cấu hình mẫu: `agent.example.yaml`, `policy.example.toml`, `platform.enterprise.toml`, `platform.gov-vn.toml` |

---

## Tài liệu Chuyên sâu

- **[Hướng dẫn Coding-Agent CLI & TUI (Setup Wizard, Trust Gate, Project Init, 50 Commands)](docs/CLI_GUIDE.md)**
- **[Hướng dẫn Hybrid RAG, Document TOC & Dual-Layer Graph KB](docs/KNOWLEDGE_AND_GRAPH_GUIDE.md)**
- **[Hướng dẫn Multi-Provider (Anthropic & Gemini), AG-UI (CopilotKit), ACP & Eval Harness](docs/PROTOCOLS_AND_EVAL_GUIDE.md)**
- **[Hướng dẫn Sử dụng SDK, Multi-Agent, RAG, Enterprise & Gov-VN](docs/USAGE_GUIDE.md)**
- **[Hướng dẫn Triển khai Production & Air-Gapped (Deployment Guide)](docs/DEPLOYMENT_GUIDE.md)**
- **[Tài liệu Ví dụ Chạy thử](examples/README.md)**
- **[Kế hoạch Thiết kế Kỹ thuật](docs/DESIGN_PLAN.md)** & **[Tiến độ Milestone M1–M6](docs/MILESTONE_CHECKLIST.md)**

---

## License

Phát hành theo giấy phép **Apache-2.0**.
