//! TurboMCP Demo - v3 Architecture
//!
//! This demo showcases the v3 zero-boilerplate MCP server API.

use turbomcp::prelude::*;

#[derive(Clone)]
struct DemoServer;

#[server(name = "turbomcp-demo", version = "3.8.0-rc.1")]
impl DemoServer {
    /// Say hello to someone
    #[tool]
    async fn hello(&self, name: Option<String>) -> String {
        let name = name.unwrap_or_else(|| "World".to_string());
        format!("Hello, {name}! Welcome to TurboMCP!")
    }

    /// Add two numbers together
    #[tool]
    async fn add(&self, a: i64, b: i64) -> McpResult<i64> {
        a.checked_add(b)
            .ok_or_else(|| McpError::invalid_params("sum exceeds i64 range"))
    }

    /// Get the current time
    #[tool]
    async fn current_time(&self) -> String {
        jiff::Timestamp::now().to_string()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Run with STDIO - the simplest possible MCP server
    DemoServer.run_stdio().await?;
    Ok(())
}
