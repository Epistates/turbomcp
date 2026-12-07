//! A handler's return value becomes its result through a conversion trait;
//! a type with none is refused at the return type, listing what each kind
//! of handler can return.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn names(&self) -> Vec<String> {
        Vec::new()
    }

    #[resource("config://app")]
    async fn config(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    #[prompt]
    async fn count(&self) -> u32 {
        0
    }
}

fn main() {}
