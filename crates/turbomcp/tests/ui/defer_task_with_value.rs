//! `defer_task` is a flag; a value is a typo for something else.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(task, defer_task = true)]
    async fn book(&self) -> String {
        String::new()
    }
}

fn main() {}
