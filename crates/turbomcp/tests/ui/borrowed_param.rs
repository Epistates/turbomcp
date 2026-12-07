//! A handler's arguments are decoded from the request into values the
//! handler owns, so a borrowed one is refused at its type, naming the owned
//! type to take instead.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn greet(&self, name: &str) -> String {
        name.to_owned()
    }
}

fn main() {}
