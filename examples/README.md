# Rago SDK — Runnable Examples (`rago-examples`)

Tất cả ví dụ chạy thử được tách riêng tại thư mục này và gọi trực tiếp qua public facade crate **`rago`** (giống hệt cách ứng dụng bên ngoài tích hợp Rago SDK).

## Danh sách Ví dụ

### Milestone 1 — Streaming Agent + `#[tool]` CLI Demo
```bash
cargo run -p rago-examples --bin m1_cli_demo -- --config configs/agent.example.yaml --mock
```

### Milestone 2 — Guardian Streaming Defense & SQLite HITL Resume
```bash
cargo run -p rago-examples --bin m2_guardian_demo
cargo run -p rago-examples --bin m2_hitl_resume_demo -- --demo-all
```

### Milestone 3 — Terminal Harness OS Sandbox, MCP (`rmcp`) & `SKILL.md`
```bash
cargo run -p rago-examples --bin m3_harness_sandbox_demo
cargo run -p rago-examples --bin m3_mcp_skills_demo
```

### Milestone 4 — Multi-Agent (`Team`, `Workflow`) & Pre-Filtered RAG (`KnowledgeBase`)
```bash
# Team 3 Agent (Coordinate + Least-Privilege) & Workflow (Parallel + Loop + SQLite Checkpoint)
cargo run -p rago-examples --bin m4_team_workflow_demo

# Dynamic Multi-Agent Autonomy (Supervisor Reflection, Swarm Handoff, Dynamic TaskBoard) & Cyclic StateGraph + Time-Travel Fork
cargo run -p rago-examples --bin m4_autonomy_demo

# Pre-Filtered RAG tiếng Việt (Điều/Khoản chunking + RagFilterHook ACL + search_knowledge)
cargo run -p rago-examples --bin m4_rag_knowledge_demo
```

### Milestone 5 — Headless `GatewayHost` Demo (`rago-gateway-sdk`)
```bash
# Pure Headless SDK Multi-Channel GatewayHost Demo (cùng 1 AgentSpec cho Telegram + Zalo OA)
cargo run -p rago-examples --bin m5_gateway_host_demo
```
*(Ứng dụng Coding-Agent CLI/TUI `rago` và các external gateway plugins Telegram/Zalo đã được tách sang repo sản phẩm riêng: **[RAGO Studio](https://github.com/kienvt/rago-studio)**.)*

### Milestone 6 — Enterprise & Gov-VN Compliance Pack + `rago-server` Control Plane
```bash
# 1. End-to-End Enterprise & Gov-VN Compliance Demo (Air-Gapped, Doc-ACL, Multi-HITL, Luật AI, HWM, VN PII, Erasure, blake3 Audit)
cargo run -p rago-examples --features gov-vn --bin m6_enterprise_gov_demo

# 2. Khởi chạy AI Platform Control Plane (`rago-server` REST/SSE + OpenAPI + Hot-Reload)
cargo run -p rago-server --features gov-vn -- configs/platform.gov-vn.toml
```

### Phase 1 — Reusable AI Agent SDK Upgrade Demo (Offline, Không cần API Key)
Minh họa trọn vẹn các năng lực Đợt 1: `FallbackModel` (503 failover), `AgentMiddleware`, Multimodal (`Image`/`File`), `ThinkingDelta` streaming qua Egress Guardian, `SaveMemoryTool`/`RecallMemoryTool`, Auto Multi-Turn Session Recall từ SQLite, và `LlmSummarizationCompactor`:
```bash
cargo run -p rago-examples --bin p1_sdk_upgrade_demo
```

### Phase 2 — Model-Agnostic Hybrid RAG, TOC Tree, Dual-Layer Graph KB & `kb-mcp` Demo (Offline)
Minh họa trọn vẹn các năng lực Đợt 2 trên 1 file SQLite duy nhất: `SqliteHybridStore` (`FTS5` + Vector + RRF + Parent Expansion), `blake3` incremental sync, bóc TOC 0-LLM, `CrossDocCitationExtractor` với `StubTarget` auto-resolution, Graph Impact Analysis (*"Điều 18 bị văn bản nào sửa đổi?"*), Pre-Filter ACL chặn tài liệu `MẬT`, `KbMcpServer` che PII đầu ra, và Right-to-Erasure:
```bash
cargo run -p rago-examples --bin p2_hybrid_graph_rag_demo
```

### Phase 3 — AG-UI 1.0 (CopilotKit), ACP Duplex Loopback & Model-Agnostic Eval Harness Demo (Offline)
Minh họa trọn vẹn các năng lực Đợt 3 không cần API key: `AgUiAdapter::for_member` xuất luồng SSE chuẩn AG-UI 1.0 + RFC 6902 `STATE_DELTA`, `AcpClient ↔ AcpServer` JSON-RPC 2.0 loopback, và `rago-eval` chấm điểm Recall@K/MRR/NDCG + ACL Leakage Probe (`0.0%`) + báo cáo Markdown CI Quality Gate:
```bash
cargo run -p rago-examples --bin p3_ecosystem_agui_acp_eval_demo
```

### Nhúng vào ứng dụng có sẵn & Đo độ trễ
```bash
# Ứng dụng Axum có đăng nhập riêng gọi agent, trả lời theo luồng, xoá hội thoại
cargo run -p rago-examples --bin embed_in_app

# Chi phí của SDK và (nếu đặt BENCH_BASE_URL) thời gian tới chữ đầu tiên với model thật
cargo run --release -p rago-examples --bin latency_bench
```
