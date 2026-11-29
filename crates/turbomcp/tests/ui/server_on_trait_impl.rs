//! `#[server]` goes on an inherent `impl`, not on a trait impl.
use turbomcp::prelude::*;

trait Greeter {
    fn greet(&self) -> String;
}

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl Greeter for S {
    fn greet(&self) -> String {
        "hello".into()
    }
}

fn main() {}
