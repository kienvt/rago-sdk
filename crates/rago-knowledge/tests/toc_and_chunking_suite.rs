#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use rago_core::{EmbeddingModel, MockModel, RagoError};
use rago_knowledge::{
    AsyncChunker, AtomicBlockChunker, ChunkKind, Chunker, CompositeTocExtractor, ContextualChunker,
    Document, ExternalTextExtractor, FixedWindowChunker, HtmlTocExtractor, KnowledgeEngine,
    LoaderRegistry, LocalHashEmbedder, MarkdownTocExtractor, NumberedOutlineExtractor,
    OcrLoaderBridge, ParentChildChunker, RawDocument, RecursiveTextChunker, SemanticChunker,
    StructuralTocChunker, TocExtractor, VnLegalTocExtractor, extract_canonical_doc_code,
};

#[test]
fn toc_extractors_parse_vn_legal_markdown_numbered_and_html() {
    // 1. VN Legal Hierarchy
    let legal_text = "\
Phần thứ I: QUY ĐỊNH CHUNG
Chương I. Phạm vi và đối tượng
Mục 1. Nguyên tắc cơ bản
Điều 1. Phạm vi điều chỉnh
Luật này quy định về quản trị trí tuệ nhân tạo.
Điều 2. Phân loại rủi ro AI
Hệ thống AI có 3 mức rủi ro.
Chương II. Trách nhiệm vận hành
Điều 18. Báo cáo sự cố nghiêm trọng
Báo cáo trong vòng 72 giờ kể từ khi phát hiện sự cố.
Phụ lục I: Danh mục lĩnh vực rủi ro cao
Y tế, năng lượng, an ninh quốc gia.";

    let vn_outline =
        VnLegalTocExtractor.extract("law-134", "Luật Trí tuệ nhân tạo 134/2025/QH15", legal_text);
    assert_eq!(vn_outline.canonical_code.as_deref(), Some("134/2025/QH15"));
    assert_eq!(vn_outline.roots.len(), 1);
    assert!(vn_outline.roots[0].title.starts_with("Phần thứ I"));
    let dieu18 = vn_outline.find_node("dieu-18").expect("Điều 18 must exist");
    assert!(dieu18.heading_path.contains("Chương II"));
    assert!(dieu18.heading_path.contains("Điều 18"));
    let sliced = vn_outline.slice_section_text(legal_text, dieu18);
    assert!(sliced.contains("72 giờ"));
    let compact = vn_outline.render_compact_toc();
    assert!(compact.contains("134/2025/QH15"));
    assert!(compact.contains("Điều 18"));

    // 2. Markdown (ignoring headings inside fenced code blocks)
    let md_text = "# Kiến trúc Rago\nIntro.\n## Lưu trữ\n```bash\n# not a heading\n```\n### SQLite FTS5\nChi tiết FTS5.";
    let md_outline = MarkdownTocExtractor.extract("arch", "Kiến trúc Rago", md_text);
    assert_eq!(md_outline.flatten_nodes().len(), 3);

    // 3. Numbered Outline
    let num_text = "1. Tổng quan\nNội dung 1.\n1.1. Mục tiêu\nNội dung 1.1.\n1.1.1. Phạm vi\nChi tiết.\n2. Triển khai\nBước làm.";
    let num_outline = NumberedOutlineExtractor.extract("spec", "Spec", num_text);
    assert_eq!(num_outline.roots.len(), 2);
    assert!(num_outline.find_node("sec-1.1.1").is_some());

    // 4. HTML Headings
    let html_text = "<html><body><h1>Tổng quan</h1><p>abc</p><h2>Bảo mật <b>DLP</b></h2><p>def</p></body></html>";
    let html_outline = HtmlTocExtractor.extract("web", "Web", html_text);
    assert_eq!(html_outline.flatten_nodes().len(), 2);
    assert_eq!(html_outline.roots[0].children[0].title, "Bảo mật DLP");

    // 5. Composite auto-detection & canonical code helper
    let auto = CompositeTocExtractor.extract("law-134", "Nghị định 142/2026/NĐ-CP", legal_text);
    assert!(auto.find_node("dieu-18").is_some());
    assert_eq!(
        extract_canonical_doc_code("Thông tư 05/2026/TT-BCA hướng dẫn").as_deref(),
        Some("05/2026/TT-BCA")
    );
}

struct MockOcrExtractor;

#[async_trait]
impl ExternalTextExtractor for MockOcrExtractor {
    async fn extract_text(&self, raw: &RawDocument) -> Result<String, RagoError> {
        Ok(format!(
            "Điều 1. Nội dung OCR từ file {} ({} bytes).",
            raw.filename,
            raw.bytes.len()
        ))
    }
}

#[tokio::test]
async fn built_in_loaders_and_ocr_bridge_parse_documents_cleanly() {
    let mut reg = LoaderRegistry::with_defaults();
    reg.register(Arc::new(OcrLoaderBridge::new(
        vec!["pdf"],
        Arc::new(MockOcrExtractor),
    )));

    let md = reg
        .load(&RawDocument::from_text(
            "d1",
            "guide.md",
            "# Hướng dẫn\nNội dung Markdown tiếng Việt.",
        ))
        .await
        .unwrap();
    assert_eq!(md.title, "Hướng dẫn");

    let html = reg
        .load(&RawDocument::from_text(
            "d2",
            "page.html",
            "<html><head><title>Cổng dịch vụ</title><script>alert(1)</script></head><body><h1>Giới thiệu</h1><p>An toàn.</p></body></html>",
        ))
        .await
        .unwrap();
    assert_eq!(html.title, "Cổng dịch vụ");
    assert!(!html.content.contains("alert(1)"));
    assert!(html.content.contains("# Giới thiệu"));

    let csv = reg
        .load(&RawDocument::from_text(
            "d3",
            "rates.csv",
            "Mức rủi ro,Thời hạn báo cáo\nCao,72 giờ\nTrung bình,7 ngày",
        ))
        .await
        .unwrap();
    assert!(csv.content.contains("| Mức rủi ro | Thời hạn báo cáo |"));
    assert!(csv.content.contains("| Cao | 72 giờ |"));

    let pdf = reg
        .load(&RawDocument {
            id: "d4".to_string(),
            filename: "cong_van.pdf".to_string(),
            mime_type: Some("application/pdf".to_string()),
            bytes: vec![0x25, 0x50, 0x44, 0x46],
            metadata: Default::default(),
        })
        .await
        .unwrap();
    assert!(pdf.content.contains("Điều 1. Nội dung OCR"));
}

#[tokio::test]
async fn all_six_common_chunkers_work_and_preserve_vietnamese_utf8() {
    let text = "\
# Chính sách Bảo vệ Dữ liệu

Đoạn mở đầu giải thích quy trình phân loại dữ liệu tiếng Việt chuẩn UTF-8 🚀.

| Mức độ | Quy định lưu trữ | Mã hóa |
| --- | --- | --- |
| Công khai | Cloud hoặc On-Prem | Tùy chọn |
| Nội bộ | On-Prem ưu tiên | TLS + AES |
| Mật | Air-Gapped 100% | Bắt buộc |
| Tối mật | Tách ly vật lý | HSM |

```rust
fn verify_clearance(level: u8) -> bool {
    level <= 2
}
```

## Quy định chi tiết
Dữ liệu cá nhân nhạy cảm phải được che giấu trước khi gửi ra ngoài. Quyền xóa dữ liệu phải hoàn tất trong 72 giờ.";

    let doc = Document::new("policy-1", "Chính sách Bảo vệ Dữ liệu", text);

    // 1. FixedWindowChunker
    let fixed = FixedWindowChunker::new(120, 30).chunk_document(&doc);
    assert!(fixed.chunks.len() >= 3);

    // 2. RecursiveTextChunker
    let rec = RecursiveTextChunker::new(180, 30).chunk_document(&doc);
    assert!(rec.chunks.len() >= 2);

    // 3. StructuralTocChunker
    let st = StructuralTocChunker::new(1200, 100).chunk_document(&doc);
    assert_eq!(st.outline.flatten_nodes().len(), 2);
    assert!(st.chunks.iter().any(|c| c.toc_node_id.is_some()));

    // 4. ParentChildChunker
    let pc =
        ParentChildChunker::new(StructuralTocChunker::new(1200, 50), 120, 20).chunk_document(&doc);
    let parents: Vec<_> = pc.chunks.iter().filter(|c| c.is_parent).collect();
    let children: Vec<_> = pc.chunks.iter().filter(|c| !c.is_parent).collect();
    assert!(!parents.is_empty());
    assert!(children.len() > parents.len());
    assert!(children.iter().all(|c| c.parent_id.is_some()));

    // 5. AtomicBlockChunker keeps code intact and repeats Markdown table header on oversized table split
    let atomic =
        AtomicBlockChunker::new(StructuralTocChunker::new(2000, 0), 160).chunk_document(&doc);
    let table_chunks: Vec<_> = atomic
        .chunks
        .iter()
        .filter(|c| c.chunk_kind == ChunkKind::Table)
        .collect();
    let code_chunks: Vec<_> = atomic
        .chunks
        .iter()
        .filter(|c| c.chunk_kind == ChunkKind::Code)
        .collect();
    assert!(
        !table_chunks.is_empty(),
        "must detect atomic Markdown table blocks"
    );
    for t in &table_chunks {
        assert!(
            t.text.starts_with("| Mức độ |"),
            "split table chunks must repeat header"
        );
    }
    assert_eq!(code_chunks.len(), 1);
    assert!(code_chunks[0].text.contains("fn verify_clearance"));

    // 6a. SemanticChunker (pluggable EmbeddingModel)
    let sem_doc = Document::new(
        "sem-1",
        "Semantic Split",
        "Hệ thống mạng nội bộ dùng tường lửa phần cứng. Cấu hình tường lửa chặn toàn bộ cổng công cộng. Nấu phở bò truyền thống cần ninh xương 8 tiếng. Gia vị phở gồm hồi quế thảo quả.",
    );
    let sem = SemanticChunker::new(Arc::new(LocalHashEmbedder::new(64)), 0.35, 300)
        .chunk_document_async(&sem_doc)
        .await
        .unwrap();
    assert!(sem.chunks.len() >= 2);

    // 6b. ContextualChunker (pluggable Model)
    let mock = Arc::new(MockModel::new("mock", "ctx-model"));
    mock.push_text("Đoạn này thuộc Chính sách Bảo vệ Dữ liệu về phân loại rủi ro.");
    mock.push_text("Đoạn này nêu quy định che giấu dữ liệu cá nhân nhạy cảm.");
    let ctx_chunker = ContextualChunker::new(StructuralTocChunker::new(2000, 0), mock);
    let ctx_out = ctx_chunker.chunk_document_async(&doc).await.unwrap();
    assert!(
        ctx_out
            .chunks
            .iter()
            .any(|c| c.text.contains("[Context: Đoạn này thuộc Chính sách"))
    );
}

struct CountingEmbedder {
    inner: LocalHashEmbedder,
    embedded_items: AtomicUsize,
}

#[async_trait]
impl EmbeddingModel for CountingEmbedder {
    fn provider_id(&self) -> &str {
        "counting"
    }
    fn model_id(&self) -> &str {
        "counting-v1"
    }
    fn dimensions(&self) -> Option<usize> {
        self.inner.dimensions()
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        self.embedded_items.fetch_add(texts.len(), Ordering::SeqCst);
        self.inner.embed(texts).await
    }
}

#[tokio::test]
async fn blake3_incremental_sync_skips_unchanged_and_reembeds_only_modified_section() {
    let embedder = Arc::new(CountingEmbedder {
        inner: LocalHashEmbedder::new(64),
        embedded_items: AtomicUsize::new(0),
    });
    let engine = KnowledgeEngine::builder()
        .with_embedder(embedder.clone())
        .build();

    let v1 = Document::new(
        "law-sync",
        "Luật Thử nghiệm 10/2026/QH16",
        "Điều 1. Phạm vi áp dụng\nNội dung điều một.\n\nĐiều 2. Nghĩa vụ báo cáo\nBáo cáo trong 72 giờ.\n\nĐiều 3. Hiệu lực thi hành\nCó hiệu lực từ 01/01/2027.",
    );

    // 1. Initial ingest embeds all 3 articles
    let r1 = engine.ingest_document(&v1).await.unwrap();
    assert!(!r1.skipped_unchanged);
    assert_eq!(r1.chunks_embedded, 3);
    assert_eq!(embedder.embedded_items.load(Ordering::SeqCst), 3);

    // 2. Re-ingest identical document -> 0 re-embeddings!
    let r2 = engine.ingest_document(&v1).await.unwrap();
    assert!(r2.skipped_unchanged);
    assert_eq!(r2.chunks_embedded, 0);
    assert_eq!(embedder.embedded_items.load(Ordering::SeqCst), 3);

    // 3. Modify ONLY Điều 2 -> re-embeds ONLY 1 chunk instead of all 3!
    let v2 = Document::new(
        "law-sync",
        "Luật Thử nghiệm 10/2026/QH16",
        "Điều 1. Phạm vi áp dụng\nNội dung điều một.\n\nĐiều 2. Nghĩa vụ báo cáo\nBáo cáo trong 24 giờ cho sự cố đặc biệt nghiêm trọng.\n\nĐiều 3. Hiệu lực thi hành\nCó hiệu lực từ 01/01/2027.",
    );
    let r3 = engine.ingest_document(&v2).await.unwrap();
    assert!(!r3.skipped_unchanged);
    assert_eq!(r3.diff.modified.len(), 1);
    assert_eq!(r3.diff.unchanged.len(), 2);
    assert_eq!(r3.chunks_embedded, 1);
    assert_eq!(embedder.embedded_items.load(Ordering::SeqCst), 4);
}
