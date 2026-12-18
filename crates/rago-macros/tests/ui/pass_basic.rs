use rago_core::{RagoError, RunContext, Tool};
use rago_macros::tool;

/// Greet a user in Vietnamese.
#[tool]
async fn greet_user(_ctx: &RunContext, name: String) -> Result<String, RagoError> {
    Ok(format!("Xin chào, {name}!"))
}

fn main() {
    let def = GreetUser.definition();
    assert_eq!(def.name, "greet_user");
}
