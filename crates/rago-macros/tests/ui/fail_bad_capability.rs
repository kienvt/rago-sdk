use rago_core::RagoError;
use rago_macros::tool;

#[tool(capability = "root_access")]
async fn bad_cap_tool(x: i32) -> Result<String, RagoError> {
    Ok(x.to_string())
}

fn main() {}
