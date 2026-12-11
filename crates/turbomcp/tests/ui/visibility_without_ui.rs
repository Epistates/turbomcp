//! Visibility only has meaning on a tool with an Apps resource.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(visibility(app))]
    async fn dashboard(&self) -> String {
        String::new()
    }
}

fn main() {}
