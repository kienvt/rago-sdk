# Ghi chú nâng cấp từ v0.4.0

Bản 0.5.0 sửa các lỗi và làm các đề xuất trong issue #4; danh sách đầy đủ ở [CHANGELOG.md](../CHANGELOG.md). Phần lớn không cần đổi gì; dưới đây là những chỗ hành vi hoặc API khác trước.

## Cần làm khi triển khai

- **Đặt `RAGO_VAULT_KEY`** (hoặc `Agent::with_vault_key`). Trước đây khi không đặt, SDK dùng một khoá cố định nằm trong mã nguồn. Nay SDK dùng khoá ngẫu nhiên chỉ tồn tại trong tiến trình: sau khi khởi động lại, các mã `[[RAGO_…]]` cũ không đổi lại được thành giá trị thật.
- **PostgreSQL:** cài mới dùng schema `rago` và bảng `rago_migrations`. Database cũ giữ nguyên bảng và dữ liệu.

- **Rust 1.94 trở lên** (do `sqlx` 0.9).
- Bảng `messages` có thêm cột `run_id`; SDK tự thêm khi khởi động. Tin nhắn cũ để trống cột này, nên `list_run_messages` trả rỗng với lượt chạy cũ.

## Hành vi đã đổi

| Phần | Trước | Nay |
|---|---|---|
| `tools: []` trong AgentSpec | Agent nhận mọi tool | Agent không có tool nào. Không khai `tools`, hoặc khai `["*"]`, vẫn là mọi tool. **Trong mã Rust, `tools: vec![]` cũng nghĩa là không có tool.** |
| Nén ngữ cảnh mặc định | Luôn cắt kết quả tool cũ | Chỉ cắt khi vượt `max_context_tokens`. `with_tool_result_pruning` giữ cách cắt cũ |
| Nội dung `KnowledgeRetriever` trả về | Nằm trong `system`, không che PII | Nằm cùng câu hỏi của người dùng, có che PII. Tắt bằng `with_mask_retrieved_context(false)` |
| Lịch sử do client AG-UI gửi | Được tin hoàn toàn | Ưu tiên lịch sử server đã lưu; chỉ nhận kết quả của tool giao diện mà server đang chờ. Đổi bằng `with_client_history_policy(ClientHistoryPolicy::UseClient)` |
| `UnmaskPolicy::KeepRedacted` | Hiện mã `[[RAGO_…]]`, không che PII mới | Thay cả hai bằng `GuardianConfig::redaction_text` (mặc định `[REDACTED]`) |
| OTP, CVV, mã PIN, mật khẩu | Không nhận ra | Được che; chỉ tool được phép mới nhận giá trị thật, không lưu và không hiện lại |
| Người dùng ngắt giữa câu trả lời | Mất phần đã nói | Phần đã nói được lưu kèm ghi chú bị ngắt |
| `Retry-After` dài hơn `max_delay_ms` | Vẫn chờ, tối đa 60 giây | Trả lỗi ngay để `FallbackModel` chuyển model |
| Model báo gọi tool nhưng không gửi lời gọi | Trả lời rỗng, thành công | Lỗi `InvalidResponse` |
| Xoá file spec trong `agent_specs_dir` | Agent vẫn còn tới khi khởi động lại | Agent bị gỡ ở lần nạp lại kế tiếp |
| `GET /v1/runs` với người không phải admin | Lọc quyền sau khi cắt `limit`, có thể thiếu | Lọc trong truy vấn, đủ `limit` |
| `{:?}` của `McpTransportConfig` | In cả token và biến môi trường | Chỉ in tên |
| `runId` AG-UI trùng với run của người khác | Ghi đè | HTTP 409 `RUN_ID_CONFLICT` |

## API đã đổi

- AG-UI theo chuẩn 1.0: `RunAgentInput.resume` là mảng (vẫn nhận một object), có thêm `status`; `RUN_FINISHED.outcome` là object `{"type":"success"}` hoặc `{"type":"interrupt","interrupts":[…]}`. Trường `interrupt` ở ngoài đã bỏ.
- Duyệt qua `resume` chỉ chạy tool khi có đồng ý rõ ràng; thiếu quyết định hoặc `cancelled` đều là từ chối.
- Thêm biến thể `ContentPart::RedactedThinking`, `ModelStreamChunk::ThinkingBlock`, `ProviderErrorCode::ContextLengthExceeded`, và hai trường `ModelRequest::tool_choice`, `parallel_tool_calls`.
- Các struct cấu hình có thêm trường: `AgentSpec` (`history`, `events`), `BudgetSpec` (`max_tool_calls`), `ModelSpec` (`context_window_tokens`), `BudgetSnapshot`, `ServerConfig`, `PlatformConfig`, `McpTransportConfig::StreamableHttp`. Mã Rust tạo các struct này trực tiếp thì thêm `..Default::default()`; `AgentSpec` nay cũng có `Default`. YAML/TOML cũ không phải sửa.
- `Storage` có thêm các hàm về phiên và lượt chạy, đều có mặc định. Backend tự viết vẫn biên dịch được; `list_sessions`, `delete_session`, `delete_inactive_sessions` báo lỗi "không hỗ trợ" cho tới khi được viết.
- `VectorStore` có thêm hàm bắt buộc `delete_by_doc_for_tenant`.
- `KnowledgeBase` tự gắn tenant vào mã tài liệu khi lưu; kết quả tìm kiếm vẫn trả mã gốc.

## Tuỳ chọn mới

- `OpenAiCompatConfig::with_think_tag_mode(ThinkTagMode::ImplicitOpen)`: cho máy chủ chỉ gửi thẻ đóng `</think>`. Khi trả lời theo luồng, chế độ mặc định không thể biết trước đoạn đầu là suy nghĩ.
- `OpenAiCompatConfig::with_first_token_timeout(…)`: chuyển sang model dự phòng sớm khi model chính im lặng.
- Câu chào hay kịch bản được phép đọc nguyên văn: bọc trong `<!-- RAGO_PUBLIC_START -->…<!-- RAGO_PUBLIC_END -->` ở `instructions`.
- Nhúng vào hệ thống có sẵn: xem [INTEGRATION_GUIDE.md](INTEGRATION_GUIDE.md). Giảm độ trễ: xem [PERFORMANCE.md](PERFORMANCE.md).
- Đọc PDF vẫn cần nối bộ trích xuất của bạn qua `OcrLoaderBridge`; Word và Excel có sẵn với feature `office`.
