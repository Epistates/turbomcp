//! MCP Apps tool URIs must use the `ui://` scheme.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(ui = "https://example.com/dashboard")]
    async fn dashboard(&self) -> String {
        String::new()
    }
}

fn main() {}
