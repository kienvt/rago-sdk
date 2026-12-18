---
name: tui-gateway-mcp-skills
description: >-
  Use when building rago-tui (ratatui + crossterm streaming & HITL modal),
  rago-gateway-sdk + external gateway plugins (Telegram/Zalo), rago-server
  (axum REST/SSE, utoipa OpenAPI, OTLP, hot-reload), rago-mcp (rmcp client),
  or rago-skills (SKILL.md progressive disclosure + blake3 hash audit).
---

# Surfaces, Gateway SDK, MCP & Skills (`rago-tui`, `rago-gateway-sdk`, `rago-server`, `rago-mcp`, `rago-skills`)

Use `context7` MCP to verify current `ratatui`, `axum`, `utoipa`, and `rmcp` APIs before implementing.

## 1. `rago-mcp` (Official `rmcp` Client)
- Depend on `rmcp` with `client`, `transport-child-process`, `transport-streamable-http-client`, and `auth` (OAuth 2.0) features.
- Wrap every discovered MCP tool into a `rago_core::Tool`:
  - Namespaced name: `<server_id>__<tool_name>` (prevents collisions with core tools).
  - Default `taint`: `TaintLevel::Untrusted`.
  - Default `capability`: `Network` / `ExternalWrite` (configurable in policy).
- Supervise `stdio` child processes with bounded exponential backoff auto-restart on unexpected crash.

## 2. `rago-skills` (`SKILL.md` Progressive Disclosure)
- Parse `SKILL.md` YAML frontmatter (`name`, `description`, optional `version`) + Markdown body + optional `scripts/` and `references/`.
- Never stuff all skill bodies into the system prompt; inject only `(name, description)` metadata and expose two meta-tools:
  - `load_skill(name)` -> returns skill instructions.
  - `read_skill_resource(name, relative_path)` -> jailed strictly inside that skill's directory (no `..` escape).
- Hash skill contents with `blake3`, enforce pinned version when configured, record `(skill_name, version, blake3_hash)` in `AuditSink`, and separate namespaces (`core:*` vs `ext:*`) so external skills cannot shadow core skills.

## 3. `rago-tui` (`ratatui` + `crossterm`)
- Use non-blocking async TEA loop (`tokio::select!` over crossterm key events, `RunEvent` stream, and tick timer).
- Panels:
  - Streaming Markdown conversation pane.
  - Live parallel tool call & sub-agent tree pane.
  - Unified diff preview pane before file writes.
  - Bottom status bar (profile, sandbox backend, token usage, estimated cost).
  - Modal HITL dialog on `RunEvent::ApprovalRequired` with `[Y]` Allow Once, `[A]` Allow Session, `[N]` Deny.
- Always restore terminal raw mode in a `Drop` guard / panic hook.

## 4. `rago-gateway-sdk` & External Plugins
- Implement `GatewayPlugin` trait (`channel_id`, `start`, `send_delta`, `send_approval_prompt`, `send_final`) and `GatewayHost` (session mapping, per-channel delta throttling/coalescing, HITL callback routing).
- Keep `plugins-examples/rago-gateway-telegram` and `plugins-examples/rago-gateway-zalo` outside Core crates; verify `cargo tree -p rago-core -p rago-agent` contains zero chat SDKs.

## 5. `rago-server` (`axum` Control Plane)
- Endpoints: `POST /v1/runs`, `GET /v1/runs/{id}/stream` (SSE), `POST /v1/runs/{id}/approve`, `GET/POST /v1/agents`, `DELETE /v1/subjects/{id}` (Right-to-Erasure when enabled), plus Webhook/gRPC bridge for polyglot external gateways.
- Multi-tenant auth extractor, hot-reload `AgentSpec` registry (`ArcSwap` + file/DB watcher), OpenAPI docs (`utoipa`), OpenTelemetry (`tracing-opentelemetry` OTLP).
