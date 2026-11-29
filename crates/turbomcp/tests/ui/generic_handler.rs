//! A handler declares no generic parameters of its own: nothing could
//! choose them when a request arrives.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn greet<T: Default>(&self) -> String {
        let _ = T::default();
        "hello".into()
    }
}

fn main() {}
