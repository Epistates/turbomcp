//! A borrowed slice is refused too, naming the `Vec` to take instead.
use turbomcp::prelude::*;

#[derive(Clone)]
struct S;

#[server(name = "s", version = "1.0.0")]
impl S {
    #[tool]
    async fn sum(&self, values: &[i64]) -> i64 {
        values.iter().sum()
    }
}

fn main() {}
