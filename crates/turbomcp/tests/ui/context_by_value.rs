//! A handler takes its context by reference.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn greet(&self, ctx: CallToolContext) -> String {
        let _ = ctx;
        "hello".into()
    }
}

fn main() {}
