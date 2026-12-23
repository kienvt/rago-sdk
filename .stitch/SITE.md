# SITE.md — GovAgent Studio (Project Constitution)

## 1. Project Vision & Scope
- **Product Name:** GovAgent Studio
- **Mission:** Ultra-lightweight, zero-trust AI Agent Workspace for government and enterprise teams. Connects to local or remote CLI coding/task agents over **ACP** (`agy acp`, `pi-acp`, `claude-agent-acp`), queries a local NotebookLM-style knowledge base over **MCP** (SQLite `FTS5` + `sqlite-vec` encrypted with `SQLCipher`), and enforces real-time PII masking, air-gapped routing, and Human-in-the-Loop (HITL) approvals via a Rust `PolicyGate`.
- **Primary Personas:**
  - Technical Lead / Solution Architect (Desktop: manages ACP agents, MCP servers, DLP policies, diff reviews).
  - Government Officer / Analyst (Desktop & Mobile: queries project notebooks with verified citations, approves sensitive actions).
- **Security Invariant:** Zero raw PII (`CCCD`, `SĐT`, `MST`, account numbers, secret document IDs) leaves the local Rust `PolicyGate` boundary. `SECRET` notebooks are hard-locked to on-premise / air-gapped LLMs.

## 2. Tech Stack & Viewport Constraints
- **Client Runtime:** Flutter (Impeller/Skia) + Rust Core via `flutter_rust_bridge` v2.
- **Avoid in UI:** Heavy blur/glassmorphism, animated gradients, or GPU-expensive shadows (optimized for low-power 2-core CPUs / 8GB RAM).
- **Desktop / Tablet Viewport (Primary):** `1280x853px` (Surface Go 2 10.5", 3:2 aspect ratio, 1920x1280 @ 150% scaling), Windows & Linux.
- **Mobile Viewport (Companion):** `390x844px` portrait, Android & iOS (connects to desktop/server Rust daemon via Tailscale or Cloudflare Tunnel).
- **Shared Chrome Architecture:**
  - Desktop Top Bar (`44px`): Brand + active Workspace/Notebook + Classification badge | Center Agent selector pill (`agy acp`, `pi-acp`, `claude-agent-acp`, `On-Prem LLM`) | Right `PII Vault` shield pill + Route badge (`Cloud` / `On-Prem`) + Theme toggle.
  - Desktop Left Rail (`240px`, collapsible): Primary nav (`Workspace`, `Notebooks`, `Templates`, `Audit & Policy`, `Settings`), recent sessions, local MCP notebooks, footer `SQLite • SQLCipher • FTS5+Vec`.
  - Desktop Right Drawer (`320px`, collapsible): Contextual Citation Viewer / Document Outline / Security Log.
  - Mobile Bottom Nav (`64px`, 3 core tabs): `Chat`, `Notebooks`, `Approvals` (with unread red badge). Header gear opens `Connection & Security Lock`.

## 3. Stitch Project Configuration & Design System Sync
- **Stitch Project Ref:** Create project `"GovAgent-Studio-24"` in Stitch; persist returned `projectId` in `.stitch/metadata.json`.
- **Source of Truth:** `.stitch/DESIGN.md` (Light Mode default; strict token parity across all 24 screens).
- **Canonical Design Block (copy verbatim into every Stitch prompt):**
  - Canvas `#F7F8FA`, Surface `#FFFFFF`, Subtle `#EEF1F5`, Hairline border `1px solid #DFE3EA`
  - Text Primary `#111827`, Secondary `#4B5563`, Muted `#6B7280`
  - Primary Accent `#1D4ED8` (Royal Gov Blue), Soft `#EFF6FF`
  - Typography: `Inter` (UI/body, Vietnamese diacritics clean) + `JetBrains Mono` (code, diffs, tool calls, audit logs, SQL/shell, token pills)
  - Radius: Cards `8px`, Inputs/Composer `10px`, Badges/Pills `999px` (classification) / `4px` (PII tokens)
  - Classification Badges: `PUBLIC` (`#059669` / `#ECFDF5`), `INTERNAL` (`#2563EB` / `#EFF6FF`), `RESTRICTED` (`#D97706` / `#FFFBEB`), `SECRET` (`#DC2626` / `#FEF2F2`)
  - PII Masked Token Pill: `#7C3AED` text on `#F5F3FF` background with `1px solid #DDD6FE` border
  - Flat minimalist elevation (1px borders, no drop-shadow clutter, no flashy AI neon gradients)

## 4. Sitemap (24 Screens — Canonical Checklist)

### Flow 1 — Onboarding & Security Entry (Desktop 1280x853)
- [x] `01-setup-wizard` — First-Run Setup Wizard (Operating mode Local/Hybrid/Air-Gapped + auto-scan `agy`, `pi`, `claude`) -> links to `02-vault-unlock`
- [x] `02-vault-unlock` — Encrypted Vault Unlock (`SQLCipher` passphrase/PIN + hardware key option + zero-retention notice) -> links to `03-workspace-switcher`
- [x] `03-workspace-switcher` — Organization / Project Workspace Switcher (cards with max classification & active agent counts) -> links to `04-main-workspace`

### Flow 2 — Core Desktop Agent Workspace (Desktop 1280x853)
- [x] `04-main-workspace` — Main 3-Pane Agent Workspace (chat stream, masked pills, tool cards, citation drawer) -> links to `05`, `06`, `07`, `08`, `13`, `14`
- [x] `05-new-session-picker` — New Session & Context Picker (select ACP agent, mode `Ask/Plan/Code`, mount MCP notebooks, set max allowed classification) -> links to `04-main-workspace`
- [x] `06-diff-file-review` — Full Diff & File Review View (side-by-side / unified diff for `fs/write_text_file` before committing to disk) -> links to `04-main-workspace`, `13-hitl-permission-modal`
- [x] `07-split-multi-agent` — Split / Multi-Agent Comparison View (side-by-side `agy acp` vs `On-Prem LLM` or dual-agent run) -> links to `04-main-workspace`
- [x] `08-templates-slash-library` — Slash Commands & Prompt Templates Library (`/plan`, `/review`, government report & official dispatch templates) -> links to `04-main-workspace`

### Flow 3 — Local Knowledge Base / NotebookLM-Style (Desktop 1280x853)
- [x] `09-notebooks-dashboard` — Notebooks Dashboard (grid of all local knowledge bases with `PUBLIC`–`SECRET` badges & MCP status) -> links to `10`, `12`
- [x] `10-notebook-detail-briefing` — Notebook Detail & Auto Briefing (summary cache, source table, MCP exposure toggle, notebook DLP checkboxes) -> links to `11`, `12`, `04`
- [x] `11-document-chunk-inspector` — Document & Chunk Inspector (PDF/DOCX page viewer + hierarchical outline tree + `Original | Masked for Agent` chunk toggle) -> links to `10-notebook-detail-briefing`
- [x] `12-ingestion-ocr-queue` — Ingestion & OCR Pipeline Queue (upload dropzone, OCR/chunking/embedding progress bars, RTX 3060 API vs CPU INT8 fallback, error retry) -> links to `10-notebook-detail-briefing`

### Flow 4 — Government Security, DLP & Audit (Desktop 1280x853)
- [x] `13-hitl-permission-modal` — HITL Security Permission Modal (`session/request_permission` overlay for `terminal/create` & `fs/write_text_file`) -> returns to `04` or `06`
- [x] `14-live-session-pii-vault` — Live Session PII Vault (in-memory `<CCCD_1>` / `<PERSON_1>` mapping table, reveal toggle with confirmation, purge RAM button) -> links to `04`, `15`
- [x] `15-audit-log-export` — Security Audit Log & Export (KPI strip, filterable monospace log table, CSV/PDF signed compliance report export) -> links to `16-policygate-rules-editor`
- [x] `16-policygate-rules-editor` — PolicyGate & DLP Rules Editor (regex/NER rule toggles, blocked path globs, command denylist, Air-Gapped routing matrix) -> links to `15-audit-log-export`

### Flow 5 — System, ACP & MCP Infrastructure (Desktop 1280x853)
- [x] `17-acp-agents-manager` — ACP Agents Manager (`agy acp`, `pi-acp`, `claude-agent-acp` paths, env vars, Test Handshake & Capabilities matrix) -> links to `18`, `19`
- [x] `18-mcp-servers-registry` — MCP Servers Registry (built-in `kb-mcp` status + external gov DB/API MCP servers, exposed tool inspector) -> links to `17`, `19`
- [x] `19-inference-storage-sync` — Inference, Storage & Daemon Sync (On-Prem LLM endpoint, Embedding API, SQLite/SQLCipher DB path & vacuum, Tailscale QR pairing) -> links to `17`, `18`, `24`

### Flow 6 — Mobile Companion Suite (Mobile 390x844)
- [x] `20-mobile-chat-citation` — Mobile Chat + Citation Bottom Sheet (compact stream, tool pills, open bottom sheet with `Local | Masked` source excerpt) -> links to `21`, `22`, `24`
- [x] `21-mobile-approvals-queue` — Mobile HITL Approvals Queue (pending permission cards from desktop/server agents with Deny / Allow Once) -> links to `20`, `22`
- [x] `22-mobile-notebooks-reader` — Mobile Notebooks & Source Reader (filterable list, outline accordion, chunk reader with masked view) -> links to `20`, `23`
- [x] `23-mobile-quick-capture` — Mobile Quick Capture & Document Upload (camera scan preview, PDF share queue, assign target notebook & classification) -> links to `22`
- [x] `24-mobile-connection-lock` — Mobile Connection & Security Lock (Tailscale daemon health, biometric/PIN lock toggle, remote session kill switch) -> links to `20`

## 5. Generation Roadmap (Order of Execution)
1. **Batch 1 (Anchor):** Generate Flow 2 first (`04`–`08`) OR generate `04-main-workspace` as visual anchor, then run Flow 1 (`01`–`03`). *(Recommended: generate `04` as anchor if customizing tokens; otherwise run strictly Flow 1 -> Flow 6.)*
2. **Batch 2:** Flow 1 — Onboarding & Security Entry (`01`–`03`, Desktop)
3. **Batch 3:** Flow 3 — Local Knowledge Base (`09`–`12`, Desktop)
4. **Batch 4:** Flow 4 — Security, DLP & Audit (`13`–`16`, Desktop)
5. **Batch 5:** Flow 5 — System, ACP & MCP (`17`–`19`, Desktop)
6. **Batch 6:** Flow 6 — Mobile Companion (`20`–`24`, Mobile `390x844`)

## 6. Creative Freedom & Future Backlog (Post-24 Screens)
- Multi-user RBAC & Department/Agency Admin console (per-department notebook permissions).
- Visual Data Analytics / Charting canvas (DuckDB/Trino query results & agency clustering scatter plots).
- Offline Air-Gapped Export Package builder (bundle encrypted `.db` + signed audit snapshot to USB).
- Full Dark Mode variant sweep (`#0E1116` canvas, `#161B22` surface, `#2B3340` borders) across all 24 screens.