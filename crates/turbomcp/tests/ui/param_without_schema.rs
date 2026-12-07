//! A tool's input schema is generated from its parameters' types, so each
//! must implement `JsonSchema`; one that doesn't is refused at its type.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[derive(serde::Deserialize)]
struct Point {
    x: i64,
}

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn plot(&self, at: Point) -> i64 {
        at.x
    }
}

fn main() {}
