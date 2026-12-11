//! Repeating one audience in a visibility list is a typo, not a merge.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(ui = "ui://dashboard", visibility(model, model))]
    async fn dashboard(&self) -> String {
        String::new()
    }
}

fn main() {}
