# Số đo hiệu năng

Đo bằng `examples/latency_bench.rs`, máy Apple M4 (10 nhân), bản `--release`, ngày 31/12/2026. Đây là số tham khảo; hãy chạy lại trên máy của bạn:

```bash
cargo run --release -p rago-examples --bin latency_bench
```

## Phần SDK tự tốn

Model giả trả lời ngay (60 đoạn chữ mỗi câu), nên toàn bộ thời gian là của SDK. Prompt gồm khoảng 5.000 ký tự hướng dẫn và 20 tin nhắn cũ.

| Cấu hình | Một lượt, trung vị | Một lượt, p95 | Lượt/giây, 64 lượt song song |
|---|---|---|---|
| Không bộ lọc, không lưu | dưới 0,1 ms | dưới 0,1 ms | trên 100.000 |
| Có bộ lọc | 2,3 ms | 2,3 ms | khoảng 2.300 |
| Có bộ lọc, lưu trong bộ nhớ | 2,3 ms | 2,4 ms | khoảng 2.300 |
| Có bộ lọc, lưu file SQLite | 2,6 ms | 2,8 ms | khoảng 1.200 |

Phần lớn chi phí là kiểm tra và che dữ liệu cá nhân trong toàn bộ prompt, nên tăng theo độ dài hội thoại.

## Thời gian tới chữ đầu tiên với model thật

Một máy chủ tương thích OpenAI, đo qua mạng, chạy hai đợt, mỗi cấu hình 10 lần mỗi đợt. Prompt đã nằm sẵn trong bộ nhớ đệm của máy chủ.

| Cấu hình | Trung vị (hai đợt) |
|---|---|
| Chỉ driver gọi model | 351 / 307 ms |
| Agent, tắt bộ lọc | 339 / 355 ms |
| Agent, bộ lọc với `holdback_bytes = 0` | 379 / 379 ms |
| Agent, bộ lọc mặc định | 596 / 611 ms |

Bộ lọc mặc định giữ lại 96 byte cuối để kiểm tra trước khi phát, nên chữ đầu tiên phải chờ model sinh đủ chừng đó. Với ứng dụng giọng nói hoặc cần phản hồi nhanh:

```rust
let guardian = GuardianConfig { holdback_bytes: 0, ..GuardianConfig::default() };
let agent = agent.with_guardian_config(Some(guardian));
```

Với giá trị 0, mã `[[RAGO_…]]` bị cắt đôi giữa hai đoạn vẫn được giữ lại cho tới khi đủ, và rò rỉ prompt vẫn bị chặn ngay khi nhận ra; nhưng phần chữ đã phát trước đó thì không thu lại được.

Muốn đo với máy chủ của bạn:

```bash
BENCH_BASE_URL=http://127.0.0.1:8000/v1 BENCH_MODEL=ten-model BENCH_API_KEY=… \
  cargo run --release -p rago-examples --bin latency_bench
```

`BENCH_EXTRA_BODY` nhận JSON gửi kèm mỗi yêu cầu, ví dụ để tắt phần suy nghĩ của model.

## Chưa đo

Tải kéo dài nhiều giờ, PostgreSQL dưới tải, `rago-server` qua HTTP, và RAG với kho tài liệu lớn.
