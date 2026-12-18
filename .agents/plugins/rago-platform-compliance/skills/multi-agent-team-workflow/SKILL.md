---
name: multi-agent-team-workflow
description: >-
  Use when designing, implementing, or testing rago-agent runtime loops,
  rago-team (Coordinate/Route/Broadcast/Tasks, Nested Team, Handoff,
  Least-Privilege & Budget Inheritance), rago-workflow (Sequence/Parallel/
  Condition/Loop with checkpoints), or rago-knowledge (RAG + RagFilterHook).
---

# Multi-Agent Team, Workflow & Knowledge (`rago-team`, `rago-workflow`, `rago-knowledge`)

Follow this runbook when implementing Milestones 1 (agent core) and 4 (multi-agent & RAG).

## 1. Unified `Member` Trait (`rago-agent` & `rago-team`)
- Both `Agent` and `Team` implement `rago_core::Member`.
- Nested teams enforce `max_nesting_depth` (default `4`) to prevent recursive delegation loops.
- Every child event wraps cleanly in `RunEvent::SubAgentEvent { parent_run_id, child_agent_id, event }` so `rago-tui`, `rago-server`, and `GatewayHost` render parallel sub-agent trees identically.

## 2. Four Team Coordination Modes (`rago-team`)
1. **`Coordinate`**: Leader agent receives dynamically generated delegation tools for its members, assigns subtasks, and synthesizes final output.
2. **`Route`**: Router classifies intent and hands the request to exactly one member.
3. **`Broadcast`**: Dispatches the same input to all members concurrently (`futures::future::join_all`) and aggregates responses.
4. **`Tasks`**: Shared `TaskBoard` with task statuses (`Pending`, `Claimed`, `Done`, `Failed`) and dependency edges; members execute ready tasks until completion or budget exhaustion.
- Support **Handoff** (transferring active session ownership) and **Background Sub-agent** (`tokio::spawn` reporting completion via event channel).

## 3. Least-Privilege, Budget & High-Water Mark Inheritance
When spawning any child `RunContext`:
- `child.allowed_capabilities = parent.allowed_capabilities.intersection(&member.capabilities)`.
- `child.budget = SharedBudgetChild::new(parent.budget.clone(), member.max_budget)` — child spending atomically decrements parent remaining budget.
- `child.taint = parent.taint.max(member.initial_taint)`.
- `child.data_classification = parent.data_classification.max(member.data_classification)`.
- Respect explicit `ContextMode::Isolated` (task prompt only) vs `ContextMode::Shared` (scoped conversation history).

## 4. Deterministic Workflow Engine (`rago-workflow`)
- `enum Step`: `Agent`, `Team`, `Fn`, `Sequence`, `Parallel`, `Condition`, `Loop { max_iters }`.
- Persist `WorkflowCheckpoint { workflow_run_id, step_cursor, typed_state_json, pending_approval }` to `Storage` after every completed step so network errors or HITL pauses resume from the exact step without re-executing side effects.

## 5. Knowledge Base & Pre-Filtered RAG (`rago-knowledge`)
- Chunk documents structurally (Markdown headings / Vietnamese legal `Điều` / `Khoản`) with configurable overlap.
- Implement `VectorStore` for `InMemoryVectorStore`, `PgVectorStore` (`feature = "pgvector"`), and `QdrantStore` (`feature = "qdrant"`).
- Always invoke `RagFilterHook::build_filter(&ctx, &query)` and push the filter directly into the vector store query (SQL `WHERE` / Qdrant `Filter`), never post-filtering after top-K retrieval.
- Expose both **Auto-RAG** (pre-turn injection) and **Agentic RAG** (`search_knowledge` tool).
