//! A tool that may never be a task has no task to start.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(task = "forbidden", defer_task)]
    async fn book(&self) -> String {
        String::new()
    }
}

fn main() {}
