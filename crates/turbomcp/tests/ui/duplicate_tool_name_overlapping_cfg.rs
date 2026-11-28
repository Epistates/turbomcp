//! Two tools under `#[cfg]` predicates that hold together may not answer to
//! the same wire name. These two differ as text and are both always true.
use turbomcp::prelude::*;

#[derive(Clone)]
struct Dup;

#[server(name = "dup", version = "1.0.0")]
impl Dup {
    #[cfg(all())]
    #[tool]
    async fn search(&self) -> String {
        "a".into()
    }

    #[cfg(not(any()))]
    #[tool(name = "search")]
    async fn search_v2(&self) -> String {
        "b".into()
    }
}

fn main() {}
