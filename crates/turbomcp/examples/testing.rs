//! Testing a server in memory with the real client: no process, no socket.
//!
//! `turbomcp::testing::connect` serves a server on one end of an in-memory
//! connection and runs the client's handshake on the other, so a test drives
//! the server exactly as a host would, through every layer, on whichever
//! revision it asks for. The tests below run with:
//!
//! ```text
//! cargo test -p turbomcp --example testing --features client
//! ```

use serde_json::json;
use turbomcp::client::{ClientBuilder, ConnectMode};
use turbomcp::prelude::*;

#[derive(Clone)]
struct Calculator;

#[server(name = "calculator", version = "1.0.0")]
impl Calculator {
    /// Divide `a` by `b`.
    #[tool]
    async fn divide(&self, a: f64, b: f64) -> McpResult<f64> {
        if b == 0.0 {
            return Err(McpError::invalid_params("b must not be zero"));
        }
        Ok(a / b)
    }
}

/// A client connected to `Calculator` in memory, on the stateless revision or
/// a stateful one.
async fn connect(mode: ConnectMode) -> turbomcp::client::Client {
    turbomcp::testing::connect(
        Calculator.into_server(),
        ClientBuilder::new("test", "1.0.0").with_connect_mode(mode),
    )
    .await
    .expect("handshake")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The same checks the tests make, so `cargo run` shows them too.
    let client = connect(ConnectMode::Auto).await;
    let result = client
        .call_tool("divide")
        .arguments(json!({ "a": 1, "b": 4 }))
        .await?;
    println!("1 / 4 = {}", result.text_content().unwrap_or_default());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn divides_on_every_revision() {
        for mode in [ConnectMode::Stateless, ConnectMode::Stateful] {
            let client = connect(mode).await;
            let result = client
                .call_tool("divide")
                .arguments(json!({ "a": 9, "b": 3 }))
                .await
                .unwrap();
            assert!(!result.is_error);
            assert_eq!(result.text_content().as_deref(), Some("3"));
        }
    }

    #[tokio::test]
    async fn a_zero_divisor_is_a_tool_error_the_model_can_read() {
        let client = connect(ConnectMode::Auto).await;
        let result = client
            .call_tool("divide")
            .arguments(json!({ "a": 1, "b": 0 }))
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(result.text_content().unwrap().contains("must not be zero"));
    }
}
