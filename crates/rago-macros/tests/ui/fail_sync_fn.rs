use rago_core::RagoError;
use rago_macros::tool;

#[tool]
fn not_async_tool(x: i32) -> Result<String, RagoError> {
    Ok(x.to_string())
}

fn main() {}
