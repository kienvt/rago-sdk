---
name: rust-proc-macro-tools
description: >-
  Use when implementing or modifying rago-macros (the #[tool] procedural macro
  that converts async Rust functions and doc comments into rago_core::Tool
  implementations with schemars JSON Schemas) and trybuild macro tests.
---

# Rust Proc-Macro Tools (`rago-macros`)

Follow this procedure when building or maintaining the `#[tool]` attribute macro in `crates/rago-macros`.

## 1. Supported Function Signature
Target user ergonomics:
```rust
/// Read a text file from the workspace.
#[rago::tool(capability = "read_fs", taint = "trusted")]
pub async fn read_workspace_file(
    ctx: &RunContext,
    /// Relative path inside the workspace.
    path: String,
    /// Optional line limit.
    max_lines: Option<usize>,
) -> Result<String, RagoError> { ... }
```

## 2. Macro Expansion Checklist
1. Parse macro attributes (`name`, `capability` / `capabilities`, `taint`) with `syn` 2.x; emit clear `syn::Error::new_spanned` diagnostics for invalid attributes or non-async functions.
2. Extract function-level `#[doc = "..."]` attributes and join/trim them into `ToolDefinition::description`.
3. Detect optional leading `ctx: &RunContext` parameter (exclude it from the JSON Schema args struct).
4. Generate a private `<FnName>Args` struct deriving `serde::Deserialize` and `schemars::JsonSchema`, forwarding parameter-level `#[doc = "..."]` attributes onto each struct field so `schemars` populates field descriptions.
5. Generate a unit struct `<PascalCaseFnName>` implementing `rago_core::Tool`:
   - `definition(&self)` returns `ToolDefinition` with schema from `schemars::schema_for!(<FnName>Args)`.
   - `execute(&self, ctx, args)` deserializes `<FnName>Args` (returning `RagoError::InvalidToolArgs` on mismatch), awaits the original function, and wraps the result into `ToolOutput`.
6. Use fully qualified paths (`::rago_core::...`, `::serde::...`, `::schemars::...`) so expansion works regardless of caller imports.

## 3. Verification
- Add UI compile-pass and compile-fail tests using `trybuild` (e.g., non-async fn fails with a clean span error; missing `Deserialize`/`JsonSchema` type produces a clear compiler message).
- Verify generated JSON Schema matches expected properties, descriptions, and required fields in unit tests.
