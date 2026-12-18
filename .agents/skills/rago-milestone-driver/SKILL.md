---
name: rago-milestone-driver
description: >-
  Use when starting, resuming, or auditing any implementation milestone (M1 to
  M6) of Rago SDK. Coordinates docs/DESIGN_PLAN.md, docs/MILESTONE_CHECKLIST.md,
  specialized domain skills, and automated milestone verification gates.
---

# Rago SDK Milestone Driver

Use this workflow whenever implementing or verifying a milestone of Rago SDK.

## Step 1: Load Current State
1. Read `docs/DESIGN_PLAN.md` (relevant block & trait contracts) and `docs/MILESTONE_CHECKLIST.md`.
2. Identify the active Milestone (`M1`..`M6`) and the next unchecked `[ ]` tasks.
3. Verify the Rust toolchain is installed (`rustc --version`, `cargo --version`). If missing, inform the user or run `./scripts/bootstrap_dev_env.sh`.

## Step 2: Activate Domain Skills by Milestone
- **M1 (Core & Provider):** Activate `rust-workspace-architect`, `rust-async-provider-sdk`, and `rust-proc-macro-tools`.
- **M2 (Guardian, Security, Storage):** Activate `guardian-streaming-defense` and `sandbox-harness-security`.
- **M3 (Harness, MCP, Skills):** Activate `sandbox-harness-security` and `tui-gateway-mcp-skills`.
- **M4 (Team, Workflow, Knowledge):** Activate `multi-agent-team-workflow`.
- **M5 (TUI & Gateway Plugins):** Activate `tui-gateway-mcp-skills`.
- **M6 (Server, Enterprise, Gov-VN):** Activate `tui-gateway-mcp-skills`, `enterprise-gov-vn-compliance`, and `rust-workspace-architect`.

Use `context7` MCP before integrating any external crate whose API might have changed (`rmcp`, `ratatui`, `axum`, `sqlx`, `ort`, `schemars`, `wiremock`).

## Step 3: Implement & Verify Exit Gate
1. Implement tasks in small, tested increments — never leave failing tests or compiler warnings.
2. Run the automated milestone verification script:
   - [verify_milestone.sh](./scripts/verify_milestone.sh) with argument `m1`..`m6` (e.g. `./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m1`).
3. Confirm ALL exit criteria in `docs/MILESTONE_CHECKLIST.md` pass before marking items `[x]`.
4. Update `docs/MILESTONE_CHECKLIST.md` with completed checkboxes and summarize test results concisely.
