# Nhúng Rago vào hệ thống có sẵn

Dành cho ứng dụng đã có đăng nhập, cơ sở dữ liệu và API riêng. Mã đầy đủ, chạy được không cần API key: [`examples/embed_in_app.rs`](../examples/embed_in_app.rs).

## 1. Chọn cách tích hợp

| Cách | Hợp khi |
|---|---|
| Nhúng crate `rago` vào ứng dụng Rust | Muốn độ trễ thấp nhất và toàn quyền với API của mình |
| Chạy `rago-server` riêng, gọi qua HTTP/SSE | Ứng dụng viết bằng ngôn ngữ khác, có sẵn client Python ở `sdks/python` |

Phần còn lại nói về cách thứ nhất. Mục 6 áp dụng cho cả hai.

## 2. Gắn người dùng của bạn vào mỗi lượt chạy

SDK tách dữ liệu theo ba giá trị: `tenant_id` (tổ chức), `subject_id` (người dùng), `session_id` (cuộc hội thoại). Lấy chúng từ phiên đăng nhập của ứng dụng, **không lấy từ nội dung request**:

```rust
let mut ctx = RunContext::new()
    .with_tenant_id(&user.tenant_id)
    .with_session_id(&session_id);
ctx.principal = Some(user);
```

`session_id` thường do client gửi lên, nên trước khi chạy hãy hỏi `storage.get_session_owner(&session_id)` và từ chối nếu phiên thuộc người khác. `rago-server` tự làm bước này; khi nhúng thì ứng dụng phải làm.

Nếu client gửi cả lịch sử hội thoại, đặt `RunInput::client_history = true` để SDK không tin các lời gọi tool do client tự viết.

## 3. Dùng chung cơ sở dữ liệu

`PostgresStore` nhận luôn pool sẵn có và giữ bảng trong schema riêng, không đụng bảng hay migration của ứng dụng:

```rust
let storage = PostgresStore::from_pool(pool.clone()).with_schema("rago")?;
storage.migrate().await?;
```

Đặt biến `RAGO_VAULT_KEY` giống nhau cho mọi tiến trình, nếu không dữ liệu cá nhân đã che sẽ không đổi lại được sau khi khởi động lại.

## 4. Đưa API có sẵn vào làm tool

Từ ít mã nhất tới nhiều nhất:

- **Khai trong YAML**, dùng `HttpApiTool`. Địa chỉ máy chủ cố định trong cấu hình, model chỉ điền tham số:

  ```yaml
  name: get_order
  description: Tra một đơn hàng theo mã.
  url: https://api.example.com/orders/{order_id}
  headers:
    Authorization: "Bearer ${ORDER_API_TOKEN}"   # biến môi trường
    X-User-Id: "{subject_id}"                    # người đang hỏi
  parameters:
    - { name: order_id, required: true, description: Mã đơn }
  response_pointer: /data
  ```

  Phương thức khác `GET` mặc định cần quyền `external_write`, nên chính sách có thể buộc người duyệt.
- **Máy chủ MCP**, có thể thêm header riêng bằng `McpServerConfig::with_header`.
- **Hàm Rust** với `#[rago::tool]`.
- **Truy vấn cơ sở dữ liệu** bằng `SqlReadOnlyTool` (SQLite) hoặc `PostgresReadOnlyTool` (feature `postgres`). Hãy nối bằng tài khoản chỉ có quyền `SELECT` trên đúng các bảng agent được xem.

Agent chỉ dùng được tool có tên trong `tools` của spec.

## 5. Trả lời theo luồng

`agent.run_stream(ctx, input)` trả về luồng `RunEvent`; ứng dụng chọn sự kiện nào gửi ra ngoài. Ba điều cần nhớ:

- Bỏ luồng giữa chừng (client ngắt kết nối) sẽ dừng lượt chạy.
- Lỗi của nhà cung cấp chỉ nên ghi log, không gửi cho người dùng.
- Với kênh công khai, ẩn phần nội bộ ngay trong spec:

  ```yaml
  events:
    hide_reasoning: true
    hide_tool_args: true
    hide_tool_output: true
  ```

Giao diện dùng AG-UI (CopilotKit…) thì dùng `AgUiAdapter` thay vì tự chuyển sự kiện; xem [PROTOCOLS_AND_EVAL_GUIDE.md](PROTOCOLS_AND_EVAL_GUIDE.md).

## 6. Giới hạn nên đặt

```yaml
model:
  context_window_tokens: 32000   # để SDK nén hội thoại vừa với model
budget:
  max_turns: 6                   # số lần gọi model
  max_tool_calls: 10             # tổng số lần gọi tool
  max_tokens: 64000
history:
  max_turns: 8                   # số câu hỏi cũ gửi lại cho model
```

Model chính nên có dự phòng: `FallbackModel` cùng `with_first_token_timeout`.

## 7. Vòng đời dữ liệu

| Việc | Khi nhúng | Qua `rago-server` |
|---|---|---|
| Liệt kê cuộc hội thoại | `storage.list_sessions` | `GET /v1/sessions` |
| Xoá một cuộc | `storage.delete_session` | `DELETE /v1/sessions/{id}` |
| Tự xoá cuộc cũ | gọi `storage.delete_inactive_sessions` định kỳ | `server.session_retention_days` |
| Xoá mọi thứ của một người | `storage.erase_subject` và `erase_subject` của kho tài liệu | `DELETE /v1/subjects/{id}` |
| Xem chi tiết một lượt chạy | `storage.get_run`, `storage.list_run_messages` | `GET /v1/runs/{id}`, `GET /v1/runs/{id}/messages` |
| Thống kê | `storage.query_runs` | `GET /v1/runs?agent_id=…&status=…&created_from=…` |

## 8. Trước khi chạy thật

- [ ] `tenant_id`, `subject_id` lấy từ phiên đăng nhập; đã thử mở phiên của người khác và bị từ chối.
- [ ] `RAGO_VAULT_KEY` đã đặt và giống nhau ở mọi tiến trình.
- [ ] Tool ghi dữ liệu có chính sách duyệt (`PolicyGate`).
- [ ] Đã chạy thử với model thật: gọi tool, ngắt giữa chừng, model lỗi.
- [ ] Đã đo thời gian tới chữ đầu tiên; xem [PERFORMANCE.md](PERFORMANCE.md).
