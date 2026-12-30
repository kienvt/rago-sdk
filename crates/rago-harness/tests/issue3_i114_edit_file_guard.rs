#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use rago_core::{RunContext, Tool};
use rago_harness::{EditFileTool, HarnessContext};
use serde_json::json;

#[tokio::test]
async fn i114_edit_file_rejects_empty_target_and_ambiguous_multi_match_unless_replace_all() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("sample.rs");
    let initial = "let x = foo();\nlet y = foo();\nlet z = bar();\n";
    std::fs::write(&file_path, initial).unwrap();

    let hctx = Arc::new(HarnessContext::new(tmp.path()).unwrap());
    let tool = EditFileTool(hctx);
    let rctx = RunContext::new();

    // 1. Empty target MUST be rejected cleanly.
    let empty_err = tool
        .execute(
            &rctx,
            json!({
                "path": "sample.rs",
                "target": "",
                "replacement": "oops"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        empty_err.to_string().contains("empty"),
        "expected empty target error, got: {empty_err}"
    );
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), initial);

    // 2. Ambiguous multi-match with replace_all omitted/false MUST be rejected without mutating file!
    let ambig_err = tool
        .execute(
            &rctx,
            json!({
                "path": "sample.rs",
                "target": "foo()",
                "replacement": "baz()"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        ambig_err.to_string().contains("2 occurrences"),
        "error should report exact match count, got: {ambig_err}"
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        initial,
        "file must remain unchanged on ambiguous edit rejection"
    );

    // 3. Explicit replace_all = true MUST replace all occurrences.
    let all_res = tool
        .execute(
            &rctx,
            json!({
                "path": "sample.rs",
                "target": "foo()",
                "replacement": "baz()",
                "replace_all": true
            }),
        )
        .await
        .unwrap();
    assert!(
        !all_res.is_error,
        "replace_all=true should succeed: {}",
        all_res.content
    );
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "let x = baz();\nlet y = baz();\nlet z = bar();\n"
    );

    // 4. Unique single match works with default replace_all=false.
    let single_res = tool
        .execute(
            &rctx,
            json!({
                "path": "sample.rs",
                "target": "bar()",
                "replacement": "qux()"
            }),
        )
        .await
        .unwrap();
    assert!(!single_res.is_error);
    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "let x = baz();\nlet y = baz();\nlet z = qux();\n"
    );
}
