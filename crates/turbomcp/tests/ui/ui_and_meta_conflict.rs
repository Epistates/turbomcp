//! `ui = …` and raw `meta("ui" = …)` would race on one metadata key.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(ui = "ui://dashboard", meta("ui" = {}))]
    async fn dashboard(&self) -> String {
        String::new()
    }
}

fn main() {}
