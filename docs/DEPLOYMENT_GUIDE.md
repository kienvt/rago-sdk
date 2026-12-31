# Rago SDK — Hướng dẫn Triển khai Production & Air-Gapped (Deployment Guide)

Tài liệu này hướng dẫn triển khai Rago SDK & `rago-server` từ môi trường máy trạm đơn lẻ đến cụm **Enterprise Hybrid** và hạ tầng **Gov-VN 100% Air-Gapped**.

---

## 1. Chọn Profile Triển khai

| Mô hình | Binary / Crate | Lưu trữ | Vector DB | Sandbox | Mạng LLM |
| --- | --- | --- | --- | --- | --- |
| **Single-Node / Dev / Embedded** | Nhúng `rago` (`standard`) hoặc `rago` CLI ([RAGO Studio](https://github.com/kienvt/rago-studio)) | SQLite WAL (`.rago/rago.db`) | In-Memory / SQLite Hybrid | macOS `Seatbelt` / Linux `Bubblewrap` | OpenAI hoặc Ollama local |
| **Enterprise Hybrid Cloud/On-Prem** | `rago-server --features enterprise,postgres` | PostgreSQL 16+ | `pgvector` hoặc `Qdrant` (gRPC) | `DockerSandbox` (read-only rootfs, cgroups) | Hybrid: OpenAI (Cấp 1–2) + vLLM/SGLang On-Prem (Cấp 3+) |
| **Gov-VN Sovereign / Air-Gapped** | `rago-server --features gov-vn,postgres` | PostgreSQL 16+ (mã hóa đĩa/TDE + phân vùng Cấp 3+) | Qdrant On-Prem / PgVector On-Prem | `DockerSandbox` (`air_gapped_only = true`, `--network=none`) | 100% On-Prem vLLM/SGLang/Ollama trong allowlist nội bộ |

---

## 2. Triển khai Enterprise Hybrid (`rago-server`)

### 2.1 Chuẩn bị Hạ tầng
1. **PostgreSQL 16+ (`PostgresStore` + tùy chọn `pgvector`):**
   - `PostgresStore::connect(&database_url)` tự động chạy migration từ `crates/rago-storage/migrations/postgres/` (tạo sẵn 6 bảng `sessions`, `messages`, `runs`, `run_checkpoints`, `memories`, `audit_logs` với cột `prev_hash`/`entry_hash` và index `(tenant_id, subject_id)`).
   - Bảng nằm trong schema riêng `rago`, nên dùng chung database với ứng dụng khác được. Đổi tên bằng `PostgresStore::from_pool(pool).with_schema("ten_schema")?`. Database tạo từ v0.4.0 trở về trước tiếp tục dùng các bảng đang có.
2. **Vector DB:**
   - **Qdrant (khuyến nghị tốc độ cao qua gRPC):** mở cổng `6334` gRPC, kết nối bằng `QdrantStore::connect("http://qdrant:6334", "rago_docs")`.
   - **PostgreSQL `pgvector`:** bật extension `CREATE EXTENSION IF NOT EXISTS vector;` và dùng `PgVectorStore`.
3. **Biến môi trường bắt buộc (không hardcode secret trong file cấu hình):**
   ```bash
   export DATABASE_URL="postgres://rago_user:<strong-pass>@postgres:5432/rago"
   export OPENAI_API_KEY="sk-..."              # chỉ cần khi dùng Hybrid Cloud cho dữ liệu Cấp 1-2
   export RAGO_PLATFORM_CONFIG="/etc/rago/platform.enterprise.toml"
   export RAGO_VAULT_KEY="<chuỗi ngẫu nhiên dài>"  # khoá mã hoá bộ che PII; mọi tiến trình dùng chung database phải đặt giống nhau
   export RUST_LOG="info,rago_server=info,rago_security=info"
   ```

### 2.2 Build Binary Production (Multi-Stage Dockerfile)
```dockerfile
# Stage 1: Build release binary
FROM rust:1.88-bookworm AS builder
WORKDIR /src
COPY . .
RUN cargo build --release -p rago-server --features enterprise,postgres

# Stage 2: Minimal distroless/slim runtime
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --no-create-home rago
COPY --from=builder /src/target/release/rago-server /usr/local/bin/rago-server
COPY configs/platform.enterprise.toml /etc/rago/platform.toml
USER rago
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rago-server", "/etc/rago/platform.toml"]
```

### 2.3 Mẫu `docker-compose.yml` (Enterprise Stack)
```yaml
services:
  postgres:
    image: pgvector/pgvector:pg16
    environment:
      POSTGRES_DB: rago
      POSTGRES_USER: rago_user
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?set POSTGRES_PASSWORD}
    volumes:
      - pg_data:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U rago_user -d rago"]
      interval: 5s
      timeout: 3s
      retries: 10

  qdrant:
    image: qdrant/qdrant:v1.13.4
    ports:
      - "127.0.0.1:6334:6334" # gRPC endpoint
    volumes:
      - qdrant_data:/qdrant/storage

  rago-server:
    build: .
    depends_on:
      postgres:
        condition: service_healthy
      qdrant:
        condition: service_started
    ports:
      - "8080:8080"
    environment:
      DATABASE_URL: postgres://rago_user:${POSTGRES_PASSWORD}@postgres:5432/rago
      OPENAI_API_KEY: ${OPENAI_API_KEY:-}
      RAGO_PLATFORM_CONFIG: /etc/rago/platform.toml
    volumes:
      - ./configs/platform.enterprise.toml:/etc/rago/platform.toml:ro
      - ./configs/agents:/etc/rago/agents:ro # Hot-reload zero-downtime via ArcSwap + notify

volumes:
  pg_data:
  qdrant_data:
```

### 2.4 API Endpoints & Zero-Downtime Hot-Reload
Sau khi `rago-server` khởi chạy:
- **Health & Readiness (Kubernetes probes):** `GET /healthz`, `GET /readyz`
- **OpenAPI 3.1 Spec tự động (`utoipa 6`):** `GET /openapi.json`
- **Quản trị Agent nóng (`ArcSwap`):**
  - `GET /v1/agents`, `POST /v1/agents` (upsert `AgentSpec` ngay lập tức không gián đoạn request đang chạy).
  - `DELETE /v1/agents/{id}` gỡ agent; lượt đang chạy vẫn chạy xong. Agent còn file spec sẽ trở lại ở lần nạp kế tiếp.
  - Hoặc thêm, sửa, xoá file `*.yaml`/`*.json` trong thư mục `server.agent_specs_dir` → `notify` tự động reload.
- **Thực thi Agent & HITL:**
  - `POST /v1/runs` (`stream: false` trả kết quả/checkpoint; `stream: true` trả `stream_url`).
  - `GET /v1/runs/{id}/stream` (HTTP Server-Sent Events phát từng `RunEvent`).
  - `POST /v1/runs/{id}/approve` (`approve_once` | `approve_session` | `deny` + `feedback`).
  - `GET /v1/runs?agent_id=&status=&created_from=&created_to=&limit=&offset=` và `GET /v1/runs/{id}/messages` để thống kê và xem lại từng lượt.
- **Quản lý hội thoại:** `GET /v1/sessions`, `DELETE /v1/sessions/{id}`; đặt `session_retention_days = 90` trong `[server]` để tự xoá hội thoại không hoạt động.
- **Right-to-Erasure (Luật BVDLCN 91/2025):**
  - `DELETE /v1/subjects/{id}` — xóa đồng bộ trên cả `Storage` (messages, checkpoints, memories, sessions) + `VectorStore` và ghi chứng thư `blake3` ẩn danh vào `audit_logs`.
- **Polyglot External Gateway Bridge (Python / Go / Node / Java):**
  - `POST /v1/gateways/{channel_id}/webhook` và `POST /v1/gateways/{channel_id}/approval` kèm header `X-Rago-Signature` (HMAC-SHA256 hex).

### 2.5 Khai báo tool trong `platform.toml`
Agent chỉ dùng được tool có tên trong `tools` của spec (hoặc mọi tool khi spec không khai `tools`).

```toml
[tools]
calculator = true
searxng_url = "http://searxng.internal:8080" # bật tool web_search

[[tools.http]]
name = "get_order"
description = "Tra một đơn hàng theo mã."
url = "https://api.example.com/orders/{order_id}"
headers = { Authorization = "Bearer ${ORDER_API_TOKEN}", X-User-Id = "{subject_id}" }
parameters = [{ name = "order_id", required = true, description = "Mã đơn" }]
response_pointer = "/data"
```

---

## 3. Triển khai Gov-VN Sovereign & 100% Air-Gapped

### 3.1 Build Offline hoàn toàn (Không cần Internet trên máy chủ nội bộ)
Trên máy chuẩn bị có Internet:
```bash
# Đóng gói toàn bộ crate Rust phụ thuộc vào vendor/
cargo vendor vendor
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF
tar -czf rago-sdk-offline-bundle.tar.gz Cargo.toml Cargo.lock crates/ configs/ vendor/ .cargo/
```

Chuyển gói `.tar.gz` vào vùng mạng cách ly (Air-Gapped) và biên dịch hoàn toàn offline:
```bash
tar -xzf rago-sdk-offline-bundle.tar.gz
cargo build --release --offline -p rago-server --features gov-vn,postgres
```
*(Nếu dùng `ml-guard` ONNX Prompt Injection Classifier, crate `ort` đã được cấu hình sẵn `load-dynamic` nên **không tải binary từ Internet khi build**. Trên máy chạy, chỉ cần chép sẵn `libonnxruntime.so` cùng model `.onnx` + `tokenizer.json` nội bộ và đặt `export ORT_DYLIB_PATH=/opt/rago/lib/libonnxruntime.so`.)*

### 3.2 Cấu hình `configs/platform.gov-vn.toml`
Kiểm tra các khóa tuân thủ bắt buộc trong [configs/platform.gov-vn.toml](../configs/platform.gov-vn.toml):
```toml
[server]
bind_addr = "0.0.0.0:8443"
require_auth = true
profile = "gov-vn"

[modules]
enterprise_routing = true
air_gapped_only = true          # Fail-closed: chặn tuyệt đối mọi outbound host ngoài allowlist
enterprise_iam = true
document_acl = true
enterprise_audit = true
tamper_evident_audit = true

[gov_vn]
enforce_ai_risk_tier = true     # Luật AI 134/2025: High-risk tự ép HITL + Watermark + 72h Alert
data_classification_hwm = true  # Luật ANDL 39/2026: 5 cấp + HWM ép Cấp 3+ On-Prem
vn_pii_pack = true              # Luật BVDLCN 91/2025: Mask/Unmask 6 loại PII VN
strict_grounded_mode = true     # Từ chối fail-closed nếu thiếu trích dẫn văn bản nội bộ
admin_docs = true               # Lọc chỉ lấy văn bản effective_status == "effective"
```

### 3.3 Triển khai LLM On-Premises (vLLM / SGLang) trong vùng Air-Gapped
1. Chạy vLLM nội bộ trên GPU server (ví dụ `https://vllm.internal.gov.vn/v1`).
2. Cấu hình `HybridRouterConfig.allowed_internal_hosts = ["*.internal.gov.vn"]` và `provider_endpoints["openai-compat"] = "https://vllm.internal.gov.vn/v1"`.
3. Mọi yêu cầu chứa dữ liệu Cấp 3–5 hoặc khi `air_gapped_only = true` sẽ:
   - Bắt buộc đi qua `openai-compat` nội bộ (`on_prem_only = true`).
   - Từ chối fail-closed (`403 PolicyDenied`) nếu endpoint trỏ ra domain công cộng hoặc chưa nằm trong allowlist.

### 3.4 Triển khai External Gateway Plugins (Telegram / Zalo OA / eOffice)
Mỗi gateway plugin là một binary độc lập (mã nguồn tham chiếu tại repo **[kienvt/rago-studio](https://github.com/kienvt/rago-studio)**) chạy ở DMZ hoặc kết nối ngược vào `rago-server`:
```bash
# Trong repo https://github.com/kienvt/rago-studio:
cargo build -p rago-gateway-telegram --release
cargo build -p rago-gateway-zalo --release
```

---

## 4. Checklist Hardening Trước Khi Go-Live

- [ ] **TLS / Reverse Proxy:** Đặt Nginx / Envoy / HAProxy phía trước `rago-server` chấm dứt TLS 1.3 (hoặc mTLS cho liên thông nội bộ), tắt buffering cho endpoint SSE (`/v1/runs/*/stream`: `proxy_buffering off;`).
- [ ] **Secret Management:** Không lưu API key / DB password / HMAC secret vào git hay `config.toml`; nạp qua Kubernetes Secrets / HashiCorp Vault / HSM vào biến môi trường.
- [ ] **Xác thực & Phân quyền:** Luôn đặt `server.require_auth = true` trên production; bật OIDC/SAML/LDAP + `DocAclRagFilter` khi có nhiều phòng ban/tenant.
- [ ] **Kiểm định Audit Hash-Chain định kỳ:** Chạy job định kỳ đọc `audit_logs` và gọi `rago_enterprise::verify_audit_chain()` để phát hiện sớm mọi hành vi sửa/xóa dù chỉ 1 byte; đẩy log realtime sang SIEM qua Syslog RFC 5424 / CEF / OTLP.
- [ ] **Kiểm định SLA 72h Incident Webhook:** Test định kỳ endpoint nhận `IncidentReport72h` của `AiLawComplianceHook` đảm bảo luôn thông suốt.
- [ ] **Observability:** Bật `[telemetry] enabled = true` trỏ về OpenTelemetry Collector nội bộ; kiểm tra lại log không chứa prompt/PII/secret thô (nhờ `tracing::instrument(skip_all)` và `ErrorScrubber`).
- [ ] **Xác minh Profile Build trước release:**
  ```bash
  ./.agents/plugins/rago-rust-engineering/skills/rust-workspace-architect/scripts/check_feature_matrix.sh
  ./.agents/skills/rago-milestone-driver/scripts/verify_milestone.sh m6
  ```
