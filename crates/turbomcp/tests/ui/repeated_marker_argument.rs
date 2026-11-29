//! A marker argument given twice is an error: one of the two would be
//! dropped without a word.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(description = "Greets", description = "Says hello")]
    async fn greet(&self) -> String {
        "hello".into()
    }
}

fn main() {}
