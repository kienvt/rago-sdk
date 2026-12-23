# UI/UX Design Specification — GovAgent Workspace (for Google Stitch AI)

## 1. Product Overview & Target Platforms
- **Product Name:** GovAgent Studio (hoặc tên nội bộ dự án)
- **Purpose:** Ultra-lightweight, privacy-first AI Agent Workspace for government/enterprise teams. Connects to local/remote CLI agents via ACP (`agy`, `pi`, `claude`), queries a local NotebookLM-style knowledge base via MCP (SQLite FTS5 + vector), and enforces real-time PII masking & Human-in-the-Loop (HITL) security approvals.
- **Target Devices:**
  - **Desktop / Tablet (Primary):** Surface Go 2 (10.5" 3:2 aspect ratio, 1920x1280 @ 150% scaling -> compact desktop viewport ~1280x853px), Windows & Linux.
  - **Mobile (Companion):** Android & iOS (390x844px portrait).
- **UI Framework Target:** Flutter (Impeller/Skia) — clean vector surfaces, minimal heavy blur/glassmorphism to preserve battery and RAM on low-power CPUs.

---

## 2. Design System & Visual Language

### Aesthetic Direction (Civic Ledger — MobiFone × Bộ Công an Light Mode)
- **Tone:** Authoritative, calm, airy, high-legibility — inspired by **Linear + Zed IDE + NotebookLM**, infused with a refined **MobiFone × Bộ Công an** sovereign identity (**Xanh MobiFone `#0060AF`**, **Đỏ Son `#E31837`**, **Vàng Sao `#F5B700`**, **Trắng Ngọc Trai `#FFFFFF`**) used cleanly on brand accents and luminous AI loading/streaming animations (never heavy dark sidebars or garish backgrounds).
- **Density:** Compact-to-comfortable (high information density without clutter, optimized for 10.5" screens).
- **Border Strategy:** Crisp 1px `#DFE3EA` hairline borders instead of heavy drop shadows; `1.5px` rotating luminous border halo (`#0060AF → #E31837 → #F5B700`) exclusively on active AI tasks.

### Color Palette (Light Mode Default — Civic Ledger × MobiFone–Bộ Công an)
#### Light Mode (Default for daytime office / gov work)
- `bg-canvas`: `#F7F8FA` (Main workspace background)
- `bg-surface`: `#FFFFFF` (Cards, panels, drawers, light left rail)
- `bg-subtle`: `#EEF1F5` (Inactive tabs, citation chips, code blocks)
- `border-default`: `#DFE3EA`
- `text-primary`: `#111827`
- `text-secondary`: `#4B5563`
- `text-muted`: `#6B7280`
- `accent-primary`: `#0060AF` (MobiFone Royal Blue — primary actions, active session)
- `accent-primary-soft`: `#EFF6FF`
- `luminous-spectrum`: `#0060AF` (Xanh MobiFone) → `#E31837` (Đỏ Son dịu) → `#F5B700` (Vàng Sao Hoàng Kim) → `#FFFFFF` (Ngọc Trai) for AI Aurora De-blur Reveal, Luminous Token Bloom, and active task border halo.
- `brand-emblem`: Minimal Shield-Star 5 cánh (`Khiên – Sao`) gradient crest.

#### Dark Mode
- `bg-canvas`: `#0E1116`
- `bg-surface`: `#161B22`
- `bg-subtle`: `#1F2630`
- `border-default`: `#2B3340`
- `text-primary`: `#F3F4F6`
- `text-secondary`: `#9CA3AF`
- `text-muted`: `#6B7280`
- `accent-primary`: `#3B82F6`
- `accent-primary-soft`: `#172554`

#### Semantic & Security Classification Colors (Strict)
- **PUBLIC:** `#059669` (Emerald) / Soft `#ECFDF5`
- **INTERNAL:** `#2563EB` (Blue) / Soft `#EFF6FF`
- **RESTRICTED:** `#D97706` (Amber) / Soft `#FFFBEB`
- **SECRET (Air-gapped / On-prem only):** `#DC2626` (Crimson) / Soft `#FEF2F2`
- **PII Masked Token Highlight:** `#7C3AED` (Violet pill background `#F5F3FF`, border `#DDD6FE`) — marks `<CCCD_1>`, `<PERSON_1>` replaced by Rust `PiiVault`.

### Typography
- **UI & Body:** `Inter` or `IBM Plex Sans` (clean Vietnamese diacritics support)
- **Code, Diffs, Tool Calls, Citations:** `JetBrains Mono`
- **Scale:**
  - App Title / H1: `16px / SemiBold` (compact desktop)
  - Section / Panel Header: `13px / SemiBold`
  - Chat Body: `14px / Regular`, line-height `1.55`
  - Metadata / Badges / Pills: `11px / Medium` (uppercase for classification labels)

### Spacing & Radius
- Base grid: `4px`
- Panel padding: `12px–16px`
- Card radius: `8px` | Input & Composer radius: `10px` | Badge/Pill radius: `999px` (full) or `4px` (tokens)

---

## 3. Core Screens & Layout Blueprints

### Screen 1: Main Desktop Workspace (3-Pane Adaptive Layout for 1280x853)
1. **Top Command Bar (Height: 44px, fixed):**
   - Left: App icon + active **Workspace / Notebook selector** + **Classification Badge** (e.g., `INTERNAL` blue or `RESTRICTED` amber).
   - Center: **Agent Selector Dropdown** (`agy acp`, `pi-acp`, `claude-agent-acp`, `On-Prem LLM`) with green connection status dot.
   - Right: **Shield Status Pill** (`PII Vault: Active • 3 masked`), **Route Indicator** (`Cloud` / `On-Prem Air-Gap`), Dark/Light toggle, Settings icon.
2. **Left Rail — Notebooks & Sources (Width: 240px, collapsible):**
   - Section 1: **Sessions** (Recent agent threads with status dot).
   - Section 2: **Local Knowledge (MCP)** — Notebook list with source count & classification dot; `+ Add Source (PDF/DOCX/MD)` button.
   - Bottom Footer: Storage status (`SQLite • 142 MB • FTS5+Vec`) & Audit Log shortcut.
3. **Center Pane — Agent Chat & Execution Stream (Fluid width):**
   - **User Message Bubble:** Right-aligned or clean full-width block; masked PII entities visually shown as subtle inline violet pills when hovered (e.g., `Nguyễn Văn A` with tooltip `Sent as <PERSON_1>`).
   - **Collapsible Thinking / Plan Block:** Subtle bordered accordion (`agent_thought_chunk` & `plan` checklist with progress ticks).
   - **Tool Call Card (ACP / MCP):** Compact monospace card showing icon + tool name (e.g., `mcp: search_knowledge`, `acp: fs/read_text_file`), status badge (`Completed 120ms`), expandable JSON/diff preview.
   - **Assistant Response:** Rendered Markdown with **clickable inline citation badges** `[1]`, `[2]` (NotebookLM-style).
   - **Bottom Composer:** Multi-line input with slash-command popup (`/plan`, `/compact`, `/review`), attach source button, Agent Mode toggle (`Ask / Plan / Code`), Send / Stop button.
4. **Right Drawer — Source Citation & Security Inspector (Width: 320px, collapsible):**
   - Tab 1: **Citations** — When user clicks `[1]`, highlights the exact retrieved chunk (`heading_path`, `page_number`, `source_file`) with a toggle: `Original (Local)` vs `Sent to Agent (Masked)`.
   - Tab 2: **Document Outline** — Hierarchical tree of chapters/clauses (NotebookLM-style) to jump quickly.
   - Tab 3: **Security Log** — Live session audit of masked tokens & blocked file reads.

### Screen 2: HITL Security Permission Modal (`session/request_permission`)
- Triggered as a centered modal overlay (dimmed backdrop, max-width `460px`) when an ACP agent requests a sensitive action (`fs/write_text_file`, `terminal/create`).
- Header: Amber warning shield + `"Agent requests permission"`.
- Body:
  - Agent name badge (`pi-acp`) + Action type (`terminal/create` or `fs/write_text_file`).
  - Code/Command block in `JetBrains Mono` showing exact command or unified code diff preview.
  - Risk badge (e.g., `PolicyGate: Medium Risk — Outside temp folder`).
- Action Footer (3 clear buttons):
  - `Deny` (Ghost/Danger outline)
  - `Allow Once` (Primary solid blue)
  - `Always Allow in Session` (Subtle border)

### Screen 3: Local Knowledge Manager (NotebookLM-style Overview)
- Header with Notebook Title, Classification Dropdown (`PUBLIC`, `INTERNAL`, `RESTRICTED`, `SECRET` — changing to `SECRET` shows notice: *"Locked to On-Prem LLM only"*).
- **Briefing Card:** Auto-generated project summary (`summary_cache`).
- **Source Grid/Table:** File name, type badge (PDF/DOCX/MD), page count, chunk count, indexing status (`Indexed FTS5+Vec`), toggle switch (`Enable for MCP`).
- **Policy Rule Box:** Quick checkboxes for what `kb-mcp` masks automatically (`CCCD / CMND`, `Phone VN`, `Tax ID (MST)`, `Internal IP/Keys`, `Person Names`).

### Screen 4: Mobile Companion View (390x844 Portrait)
- Single-column layout reusing the exact visual tokens.
- Top bar: Active Notebook + Shield status icon + Agent pill (`Remote Daemon • Tailscale`).
- Chat stream with compact collapsed tool cards and tappable `[1]` citation badges that open a **bottom sheet** showing the source excerpt.
- Bottom navigation (3 tabs): `Chat`, `Notebooks`, `Approvals` (with unread red badge when Desktop/Server agent awaits HITL permission).

---

## 4. Ready-to-Paste Prompts for Google Stitch AI

### Prompt 1 — Main Desktop Workspace (Surface Go 2)
> Design a clean, modern, high-legibility desktop AI coding and government knowledge workspace called "GovAgent Studio" for a 1280x853 viewport. Light mode with `#F7F8FA` canvas, `#FFFFFF` panels, crisp `1px` `#DFE3EA` borders, `#1D4ED8` royal blue accents, Inter UI font, and JetBrains Mono for code/tools. Layout has 3 panes:
> 1. Top bar (44px): workspace title, classification badge "INTERNAL", center dropdown selector "agy acp" with green dot, right status pill "PII Vault: 3 masked" with purple shield icon.
> 2. Left sidebar (240px): Sessions list and "Local Knowledge (MCP)" notebooks list with small colored security dots, plus bottom status "SQLite • FTS5+Vec".
> 3. Center chat stream: user prompt containing an inline purple pill tooltip "Nguyễn Văn A (sent as <PERSON_1>)", a collapsible "Thinking & Plan" accordion, a compact tool card "mcp: search_knowledge • 120ms", assistant Markdown answer with inline clickable citation badges [1] [2], and a bottom composer with "/plan" slash menu hint and mode selector "Ask / Plan / Code".
> 4. Right drawer (320px): "Source Citation" panel showing a PDF excerpt with heading path "Chương II > Điều 5", page badge "p.12", and a segmented toggle "Local Original | Masked for Agent".

### Prompt 2 — Security Permission Modal (HITL)
> Design a desktop security approval modal overlay for "GovAgent Studio" using the same crisp light design system (`#FFFFFF` card, `8px` radius, `1px` border, Inter + JetBrains Mono). Header shows an amber shield icon and title "Agent Permission Request". Sub-header shows badge "pi-acp" requesting "terminal/create". Center displays a monospace dark code block previewing a shell command or file diff, plus a subtle amber alert banner "PolicyGate: Command reads outside workspace root". Footer has three aligned buttons: "Deny", "Allow Once" (primary `#1D4ED8`), and "Always Allow in Session".

### Prompt 3 — Mobile Companion App (Android / iOS)
> Design a 390x844 mobile companion app screen for "GovAgent Studio" matching the desktop light theme (`#F7F8FA` bg, `#FFFFFF` cards, `#1D4ED8` accent, crisp hairline borders). Top app bar shows "INTERNAL" badge, agent pill "Server • Tailscale" with green dot, and shield icon. Main chat shows compact agent answer with tappable [1] citation chip, a collapsed tool call pill "mcp: search_knowledge ✓", and a docked bottom navigation bar with 3 tabs: "Chat", "Notebooks", and "Approvals" (with a red notification dot "1"). Include an open bottom sheet at the lower half showing the source excerpt for citation [1] with heading path and "Local / Masked" toggle.