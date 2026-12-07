//! # Hello World Server (v4)
//!
//! The simplest possible MCP server — one tool, minimal code — and a direct port
//! of the v3 `hello_world.rs` example, demonstrating that the v4 macro surface is
//! source-compatible for the common case.
//!
//! Run with: `cargo run -p turbomcp --example hello_world`

use turbomcp::prelude::*;

#[derive(Clone)]
struct HelloServer;

#[server(name = "hello", version = "1.0.0")]
impl HelloServer {
    /// Say hello to someone.
    #[tool(description = "Say hello to someone")]
    async fn hello(&self, name: String) -> McpResult<String> {
        Ok(format!("Hello, {name}!"))
    }
}

#[tokio::main]
async fn main() -> Result<(), turbomcp::ProtocolError> {
    // Logs go to stderr: stdout carries the protocol. An internal error's
    // details land here, since the client only gets a reference to them.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    HelloServer.run_stdio().await
}
