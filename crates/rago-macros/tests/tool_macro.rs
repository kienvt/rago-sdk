#![allow(clippy::unwrap_used, clippy::expect_used)]

use rago_core::{RagoError, RunContext, TaintLevel, Tool, ToolCapability};
use rago_macros::tool;

/// Add two 64-bit integers together.
#[tool(capability = "read_fs", taint = "trusted")]
async fn add_numbers(
    /// First operand.
    a: i64,
    /// Second operand.
    b: i64,
) -> Result<String, RagoError> {
    Ok((a + b).to_string())
}

/// Echo message with run context metadata.
#[tool(name = "ctx_echo", capability = "network", taint = "untrusted")]
async fn echo_with_context(
    ctx: &RunContext,
    /// Message to echo back.
    msg: String,
    /// Optional suffix.
    suffix: Option<String>,
) -> Result<String, RagoError> {
    let tail = suffix.unwrap_or_default();
    Ok(format!("[{}] {}{}", ctx.tenant_id, msg, tail))
}

#[tokio::test]
async fn macro_generates_definition_schema_and_executes() {
    let tool = AddNumbers;
    let def = tool.definition();
    assert_eq!(def.name, "add_numbers");
    assert_eq!(def.description, "Add two 64-bit integers together.");
    assert_eq!(def.capabilities, vec![ToolCapability::ReadFs]);
    assert_eq!(def.default_taint, TaintLevel::Trusted);

    let props = def.parameters_schema.get("properties").unwrap();
    assert!(props.get("a").is_some());
    assert!(props.get("b").is_some());

    let ctx = RunContext::new();
    let out = tool
        .execute(&ctx, serde_json::json!({ "a": 19, "b": 23 }))
        .await
        .unwrap();
    assert_eq!(out.content, "42");
    assert!(!out.is_error);
}

#[tokio::test]
async fn macro_supports_run_context_and_elevates_taint() {
    let tool = EchoWithContext;
    let def = tool.definition();
    assert_eq!(def.name, "ctx_echo");
    assert_eq!(def.default_taint, TaintLevel::Untrusted);

    // Ensure `ctx` is excluded from JSON schema properties.
    let props = def.parameters_schema.get("properties").unwrap();
    assert!(props.get("ctx").is_none());
    assert!(props.get("msg").is_some());
    assert!(props.get("suffix").is_some());

    let ctx = RunContext::new().with_tenant_id("gov-vn");
    let out = tool
        .execute(
            &ctx,
            serde_json::json!({ "msg": "Xin chào", "suffix": "!" }),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "[gov-vn] Xin chào!");
    assert_eq!(out.taint, TaintLevel::Untrusted);
}

#[test]
fn trybuild_ui_tests() {
    let t = trybuild::TestCases::new();
    t.pass("tests/ui/pass_basic.rs");
    t.compile_fail("tests/ui/fail_sync_fn.rs");
    t.compile_fail("tests/ui/fail_bad_capability.rs");
}
