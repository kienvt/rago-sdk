# Rago SDK — Hướng dẫn Hybrid RAG, Document TOC & Dual-Layer Graph KB

Tài liệu này hướng dẫn sử dụng nền tảng Tri thức (`rago-knowledge`, `KbMcpServer` trong `rago-mcp`, và REST API trong `rago-server`) theo thiết kế **100% Model-Agnostic**: SDK cung cấp trọn bộ nền tảng, pipeline và thư viện common, còn dự án tích hợp tự do chọn (hoặc không dùng) model tùy ngôn ngữ và quy mô bài toán.

---

## 1. Nguyên tắc Model-Agnostic & 3 Preset Sẵn Dùng

Mọi thành phần có thể dùng AI (`EmbeddingModel`, `Reranker`, `GraphExtractor`, `QueryTransformer`, `SemanticChunker`/`ContextualChunker`) đều là trait pluggable với mặc định **Zero-Model / `NoOp`**.

| Preset | Khởi tạo nhanh | Thành phần | Khi nào dùng |
| --- | --- | --- | --- |
| **1. `ZeroModelLightweight`** | `KnowledgeEngine::zero_model_in_memory()` hoặc `KnowledgeEngine::zero_model_sqlite(path)` | SQLite `FTS5` / BM25 + `DocumentOutline` TOC + `TocHierarchy & CrossDocCitation Graph` (**0 LLM, 0 Embedding**) | Máy trạm offline, laptop cấu hình thấp, tra cứu văn bản pháp quy/kỹ thuật chính xác |
| **2. `HybridLocalFirst`** | `KnowledgeEngine::hybrid_sqlite(path, embedder)` | 1 file SQLite duy nhất: `FTS5` + Vector `f32` BLOB + RRF + TOC + SQLite Recursive CTE Graph | Desktop app (như GovAgent Studio), CLI Agent cá nhân, tổ chức vừa và nhỏ |
| **3. `EnterpriseGraphRag`** | `KnowledgeEngine::builder()...build()` | Tự lắp ghép `PgVectorStore` / `QdrantStore` / `OpenSearchStore` / `MilvusStore`, `PostgresGraphStore` / `Neo4jGraphStore`, `HttpReranker`, `ParentChildChunker`, `LlmEntityRelationExtractor`, `MultiQueryTransformer` | Hệ thống AI đa tenant hàng triệu chunk, Hybrid Cloud/On-Prem, Gov-VN |

### Bảng Backend Storage Hỗ trợ Sẵn (0 phụ thuộc C++ nặng)

| Loại | Backend | Feature Flag | Pre-Filter ACL Native |
| --- | --- | --- | --- |
| **Vector / Hybrid** | `InMemoryVectorStore` + `InMemoryBm25Index` | Mặc định | RAM pre-filter trước khi chấm điểm |
| **Vector / Hybrid** | `SqliteHybridStore` (`FTS5` + `kb_vectors` BLOB) | `sqlite` (`standard`) | SQLite `json_extract` + `json_each` WHERE |
| **Vector** | `PgVectorStore` (PostgreSQL `pgvector`) | `pgvector` (`enterprise`) | PostgreSQL JSONB parameterized WHERE |
| **Vector** | `QdrantStore` (Qdrant gRPC port `6334`) | `qdrant` (`enterprise`) | Qdrant Protobuf `Filter` trong HNSW |
| **Vector + Lexical** | `OpenSearchStore` (OpenSearch 2.x / ES 8.x HTTP) | `opensearch` (`enterprise`) | Native `bool.filter` (BM25) & `knn.<field>.filter` |
| **Vector** | `MilvusStore` (Milvus 2.4+ / Zilliz REST v2) | `milvus` (`enterprise`) | Native Milvus boolean expression `filter` |
| **Graph KB** | `InMemoryGraphStore` | Mặc định | Per-hop BFS ACL check |
| **Graph KB** | `SqliteGraphStore` (SQL Recursive CTE) | `sqlite` (`standard`) | Recursive CTE ACL trên từng hop |
| **Graph KB** | `PostgresGraphStore` (Postgres Recursive CTE) | `pgvector` (`enterprise`) | Recursive CTE JSONB ACL trên từng hop |
| **Graph KB** | `Neo4jGraphStore` (Neo4j 5.x HTTP Query API v2) | `neo4j` (`enterprise`) | Cypher `ALL(n IN nodes(p))` & `ALL(r IN relationships(p))` ACL |

---

## 2. Thư viện Bóc Mục lục (`TocExtractor` — 0 LLM) & Document Loaders

### 2.1 `TocExtractor`
Tự động phân tích cấu trúc tài liệu ra cây `DocumentOutline` (`Vec<TocNode>`) kèm `canonical_code` (VD: `134/2025/QH15`, `142/2026/NĐ-CP`) và `byte_range` chuẩn UTF-8:
- `VnLegalTocExtractor`: nhận diện `Phần` → `Chương` / `Phụ lục` → `Mục` → `Điều` → `Khoản`.
- `MarkdownTocExtractor`: nhận diện `#`..`######` (bỏ qua `#` bên trong code block ```` ``` ````).
- `NumberedOutlineExtractor`: nhận diện `1.` → `1.1.` → `1.1.1.`.
- `HtmlTocExtractor`: nhận diện `<h1>`..`<h6>`.
- `CompositeTocExtractor`: tự động chọn bộ phân tích tối ưu nhất.

```rust
use rago::{CompositeTocExtractor, TocExtractor};

let outline = CompositeTocExtractor.extract("law-134", "Luật AI 134/2025/QH15", content);
println!("{}", outline.render_compact_toc());
if let Some(dieu_18) = outline.find_node("dieu-18") {
    let text = outline.slice_section_text(content, dieu_18);
    println!("{text}");
}
```

### 2.2 `DocumentLoader` & `LoaderRegistry`
- Built-in pure-Rust (zero bloat): `MarkdownLoader`, `PlainTextLoader`, `HtmlLoader`, `JsonCsvLoader` (chuyển bảng CSV/JSON thành Markdown table).
- Feature `office`: `DocxLoader` (Word) và `SpreadsheetLoader` (`.xlsx`, `.xls`, `.ods`), tự có trong `LoaderRegistry::with_defaults()`.
- Mở rộng PDF / OCR: implement `ExternalTextExtractor` và bọc bằng `OcrLoaderBridge::new(vec!["pdf"], extractor)` rồi đăng ký vào `LoaderRegistry`.

---

## 3. 6 Chiến lược Chunking Common (`Chunker` & `AsyncChunker`)

| Chiến lược | Struct | Đặc điểm | Khuyến nghị |
| --- | --- | --- | --- |
| 1. Fixed Window | `FixedWindowChunker` | Cửa sổ ký tự UTF-8 + overlap | Log, transcript không cấu trúc |
| 2. Recursive Text | `RecursiveTextChunker` | Cắt đệ quy `\n\n` → `\n` → câu → khoảng trắng | Bài viết, email, ghi chú |
| 3. Structural TOC | `StructuralTocChunker` *(mặc định)* | Cắt theo `TocExtractor`, gắn `toc_node_id` & `heading_path` | Luật, Thông tư, SOP, docs kỹ thuật |
| 4. Parent-Child | `ParentChildChunker<C>` | Tìm trên Child nhỏ, tự bung Parent đầy đủ khi trả về | Báo cáo dài cần đủ ngữ cảnh |
| 5. Atomic Block | `AtomicBlockChunker<C>` | Giữ nguyên khối bảng Markdown/Code; tự lặp header nếu bảng quá dài | Biểu mẫu, tài liệu kỹ thuật/tài chính |
| 6. Model-Assisted | `SemanticChunker` / `ContextualChunker<C>` | Cắt theo độ tụt cosine hoặc thêm câu dẫn ngữ cảnh bằng model do bạn chọn | Tài liệu tự sự dài, kho tri thức cao cấp |

---

## 4. Pipeline Truy xuất 6 Chặng & Incremental Sync `blake3`

1. **Incremental Sync (`SyncLedger`):** mọi lần `ingest_document` đều băm `blake3` toàn văn và từng chunk:
   - Tài liệu không đổi → bỏ qua hoàn toàn (`skipped_unchanged = true`, `chunks_embedded = 0`).
   - Sửa 1 Điều trong văn bản 50 Điều → chỉ re-embed đúng chunk của Điều thay đổi.
2. **Pre-Filtered 6-Stage `RetrievalPipeline` (`search_hybrid`):**
   - **Chặng 0 (Bắt buộc):** `RagFilterHook::build_filter` chạy **trước** khi tìm kiếm trên CẢ nhánh Lexical (BM25/FTS5), Vector, và Graph K-Hop.
   - **Chặng 1:** `QueryTransformer` (`IdentityQueryTransformer` hoặc `MultiQueryTransformer`).
   - **Chặng 2:** Multi-Branch Recall (Lexical + Vector + Graph evidence chunks).
   - **Chặng 3:** `ScoreFuser` (`ReciprocalRankFusion` `k=60` hoặc `WeightedLinearFusion`).
   - **Chặng 4:** `Reranker` (`NoOpReranker` mặc định, hoặc `HttpReranker::new(endpoint, model_id)` tương thích vLLM/TEI/Cohere/Jina có tùy chọn `with_fail_open(true)`).
   - **Chặng 5:** Parent Expansion + Grounded Citations + High-Water Mark `max_classification`.

---

## 5. Dual-Layer Knowledge Graph (0 LLM mặc định + Tùy chọn LLM)

### 4 Graph Extractors (`GraphExtractor`)
1. `TocHierarchyExtractor` *(0 LLM)*: `Document -[HAS_SECTION]-> Section -[HAS_SECTION]-> SubSection`.
2. `CrossDocCitationExtractor` *(0 LLM)*: tự động bắt trích dẫn mã văn bản VN (`134/2025/QH15`, `142/2026/NĐ-CP`, `Điều 18 Luật ...`), Markdown links, Wiki links và phân loại cạnh `IMPLEMENTS` / `AMENDS` / `REPLACES` / `REFERENCES`. Tự tạo `StubTarget` và **tự động nối thành cạnh sống** bất kể thứ tự nạp tài liệu!
3. `RulePatternEntityExtractor` *(0 LLM)*: trích thực thể theo regex/từ khóa do dự án tự cấu hình.
4. `LlmEntityRelationExtractor` *(tùy chọn `Arc<dyn Model>` + `OntologySpec`)*: trích bộ ba ngữ nghĩa JSON, degrade an toàn khi model lỗi.

### 4 Graph Query Strategies (Tất cả đều ACL-Aware trên từng Hop)
- `GraphQueryMode::Impact` (`StructuralImpactQuery`): tra cứu văn bản/điều đang sửa đổi, thay thế, hướng dẫn một tài liệu/điều khoản.
- `GraphQueryMode::LocalKHop` (`LocalKHopQuery`): mở rộng lân cận `1..K` hop; dừng ngay lập tức tại node/cạnh vượt quyền `clearance_level`.
- `GraphQueryMode::ShortestPath` (`PathFindingQuery`): tìm chuỗi liên hệ ngắn nhất hợp lệ giữa 2 tài liệu/thực thể.
- `GraphQueryMode::GlobalCommunity` (`GlobalCommunityQuery`): truy vấn tổng hợp trên các `Community` summary node.

---

## 6. 4 Agentic Tools, `kb-mcp` Server & REST API

- **Gắn vào Agent chỉ với 1 dòng:**
  ```rust
  for tool in rago::knowledge_tools(Arc::clone(&engine)) {
      tools.register_arc(tool);
  }
  ```
  Gồm: `search_knowledge`, `query_knowledge_graph`, `get_document_toc`, `get_document_section`.
- **Xuất thành dịch vụ MCP (`KbMcpServer`) cho Agent ngoài (`agy acp`, `claude-agent-acp`):**
  ```rust
  let mcp = rago::KbMcpServer::new(engine)
      .with_pii_masker(Arc::new(rago::FnPiiMasker(|s| /* che PII trước khi rời máy */ s.to_string())));
  ```
- **REST API trên `rago-server` (`AppState::with_knowledge_engine(engine)`):**
  - `POST /v1/knowledge/ingest`
  - `GET /v1/knowledge/docs/{id}/toc`
  - `POST /v1/knowledge/search`
  - `POST /v1/knowledge/graph/query`

Chạy demo đầy đủ hoàn toàn offline:
```bash
cargo run -p rago-examples --bin p2_hybrid_graph_rag_demo
```
