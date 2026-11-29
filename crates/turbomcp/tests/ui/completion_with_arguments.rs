//! `#[completion]` takes no arguments; one given would be ignored.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[completion(name = "complete")]
    async fn complete(
        &self,
        _params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        Ok(neutral::CompleteResult::new(vec![]))
    }
}

fn main() {}
