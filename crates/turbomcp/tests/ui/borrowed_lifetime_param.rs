//! A type that borrows through a lifetime argument is refused as well, for
//! a prompt argument as for a tool's.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[prompt]
    async fn quote(&self, text: std::borrow::Cow<'_, str>) -> String {
        text.into_owned()
    }
}

fn main() {}
