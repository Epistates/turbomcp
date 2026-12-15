//! A deferred start needs a tool that can run as a task.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool(defer_task)]
    async fn book(&self) -> String {
        String::new()
    }
}

fn main() {}
