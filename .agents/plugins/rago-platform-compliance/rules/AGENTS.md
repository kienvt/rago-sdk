---
description: Architectural boundaries for Multi-Agent, TUI, Gateway SDK, Server, Enterprise Pack, and Gov-VN Compliance Pack.
---

# Rago Platform, Gateway & Compliance Boundaries

1. **Decoupled Gateways:** Core crates (`rago-core`, `rago-agent`, `rago-team`, `rago-workflow`) MUST NEVER import Telegram, Zalo, Teams, Slack, or eOffice dependencies. Only `plugins-examples/rago-gateway-*` or external crates implement `rago_gateway_sdk::GatewayPlugin`.
2. **Least-Privilege Multi-Agent:** Sub-agents and nested teams MUST inherit the intersection of capabilities (`parent ∩ child`), bounded remaining budget (`min(child, parent.remaining)`), and escalated taint/data-classification (`max(parent, child)`).
3. **Pre-Filtered RAG Only:** `RagFilterHook` MUST execute before vector similarity search (DB/vector pre-filtering). Never retrieve unauthorized chunks and post-filter in memory.
4. **Dual Toggle (Compile-Time + Runtime):** Every Enterprise (`rago-enterprise`) and Gov-VN (`rago-gov-vn`) capability must remain gated by its Cargo feature flag AND controllable at runtime via `platform.toml` / `AgentSpec` with `NoOp` fallback when disabled.
5. **Gov-VN Fail-Closed Compliance:** When `air_gapped_only = true` or `data_classification >= 3`, outbound calls to public cloud LLM endpoints MUST fail closed (never silently fall back to public OpenAI). When `strict_grounded_mode = true`, answers without valid internal document citations MUST be refused.
