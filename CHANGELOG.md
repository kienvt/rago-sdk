# Changelog

Theo [Keep a Changelog](https://keepachangelog.com/vi/1.1.0/). Trước 1.0, bản tăng số giữa (`0.x`) có thể đổi API.

## [0.5.0] - chưa phát hành

Cách chuyển từ v0.4.0: [docs/UPGRADE_NOTES.md](docs/UPGRADE_NOTES.md).

### Thêm

- Phiên: `list_sessions`, `delete_session`, `delete_inactive_sessions`; API `GET /v1/sessions`, `DELETE /v1/sessions/{id}`; `server.session_retention_days`.
- Lượt chạy: tin nhắn lưu kèm `run_id`, `list_run_messages`, `GET /v1/runs/{id}/messages`; `query_runs` và bộ lọc theo agent, trạng thái, thời gian, người dùng, phân trang.
- `DELETE /v1/agents/{id}` và `AgentRegistry::remove`; xoá file spec cũng gỡ agent.
- `budget.max_tool_calls`, `history.max_turns`, `history.max_messages`, `model.context_window_tokens`.
- `events.hide_reasoning`, `events.hide_tool_args`, `events.hide_tool_output`; `ReasoningEventMode::Hidden`.
- Tool: `HttpApiTool` khai bằng YAML/TOML, `PostgresReadOnlyTool`, `CalculatorTool`, `WebSearchTool` (SearXNG, Tavily).
- Đọc Word và Excel với feature `office`.
- Header tuỳ ý cho MCP Streamable HTTP.
- `ToolChoice`, `ThinkTagMode`, `first_token_timeout`, `ClientHistoryPolicy`.
- `rago-client` (Python): các hàm tương ứng với những API trên.
- Tài liệu nhúng, số đo hiệu năng, ví dụ `embed_in_app` và `latency_bench`.

### Sửa

- Các lỗi chạy agent, driver, AG-UI, lưu trữ và bảo mật trong issue #4.
- Câu lệnh canary không còn đổi ở mỗi lượt, nên máy chủ model dùng lại được bộ nhớ đệm prompt.

### Đổi

- Phiên bản trong `Cargo.toml` khớp với tag (trước đây luôn là 0.1.0).
- Khai báo Rust tối thiểu 1.94, theo yêu cầu của `sqlx` 0.9. README trước đây ghi 1.85.

## [0.4.0] - 2026-12-30

Sửa theo issue #3: vault che PII được lưu mã hoá, AG-UI, HITL bền, prompt caching của Claude, OAuth cho MCP.

## [0.3.0] - 2026-12-30

Sửa theo issue #2: duyệt qua nhiều tầng agent, tính chi phí của agent con, phân quyền trên đồ thị tri thức, `SkillCatalog`.

## [0.2.0] - 2026-12-30

Sửa theo issue #1: duyệt và khôi phục trong Team/Workflow, sandbox và gateway, xoá tài liệu và lọc theo tổ chức trong kho tri thức.

## [0.1.0] - 2026-12-29

Bản đầu tiên, gồm cả lịch sử lượt chạy, tool SQL/HTTP/CSV chỉ đọc và client Python.
