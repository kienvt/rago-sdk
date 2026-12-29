#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_core::RunContext;
use rago_guardian::MaskVault;
use rago_knowledge::{Document, KnowledgeEngine};
use rago_mcp::{FnPiiMasker, KbMcpServer};
use serde_json::json;

#[tokio::test]
async fn kb_mcp_server_serves_all_four_tools_and_masks_outbound_pii() {
    let engine = Arc::new(KnowledgeEngine::zero_model_in_memory());
    let doc = Document::new(
        "citizen-case",
        "Hồ sơ công dân 01/2026/CV-DV",
        "Điều 1. Thông tin liên hệ\nCông dân Nguyễn Văn A, email nguyenvana@gov.vn, số thẻ 001090123456, gửi phản ánh về Điều 18 Luật 134/2025/QH15.",
    );
    engine.ingest_document(&doc).await.unwrap();

    // Wire outbound PII masker using rago_guardian::MaskVault so raw email/CCCD never leave kb-mcp!
    let masker = Arc::new(FnPiiMasker(|raw: &str| {
        let mut vault = MaskVault::new();
        let masked = vault.mask(raw);
        masked.replace("001090123456", "[MASKED_CCCD_1]")
    }));

    let server = KbMcpServer::new(engine).with_pii_masker(masker);
    let ctx = RunContext::new();

    // 1. JSON-RPC initialize & tools/list
    let init = server
        .handle_jsonrpc(
            &ctx,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "rago-kb-mcp");

    let listed = server
        .handle_jsonrpc(
            &ctx,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"search_knowledge"));
    assert!(names.contains(&"query_knowledge_graph"));
    assert!(names.contains(&"get_document_toc"));
    assert!(names.contains(&"get_document_section"));

    // 2. tools/call `search_knowledge` -> outbound PII MUST be masked!
    let call_resp = server
        .handle_jsonrpc(
            &ctx,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "search_knowledge",
                    "arguments": { "query": "Nguyễn Văn A", "top_k": 3 }
                }
            }),
        )
        .await;
    let content_text = call_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !content_text.contains("nguyenvana@gov.vn"),
        "raw email must be masked by KbMcpServer!"
    );
    assert!(
        !content_text.contains("001090123456"),
        "raw CCCD must be masked by KbMcpServer!"
    );
    assert!(content_text.contains("[MASKED_CCCD_1]"));

    // 3. Stdio newline-delimited JSON-RPC loop test (get_document_toc + ping)
    let input_stream = concat!(
        r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"get_document_toc","arguments":{"doc_id":"citizen-case"}}}"#,
        "\n"
    );
    let mut output_buf: Vec<u8> = Vec::new();
    server
        .serve_stdio_lines(&ctx, input_stream.as_bytes(), &mut output_buf)
        .await
        .unwrap();
    let out_str = String::from_utf8(output_buf).unwrap();
    let lines: Vec<&str> = out_str.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].contains("Điều 1. Thông tin liên hệ"));
}
