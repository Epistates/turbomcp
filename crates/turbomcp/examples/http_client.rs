//! A client over Streamable HTTP, reading a typed structured result.
//!
//! The example serves a tool on a local port and connects to it with
//! `client::connect_http`, so it runs on its own:
//!
//! ```text
//! cargo run -p turbomcp --example http_client --features http-client
//! ```
//!
//! Against a server of your own, keep the client half and point
//! `connect_http` at its URL.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use serde_json::json;
use turbomcp::CancellationToken;
use turbomcp::client::{ClientBuilder, ClientError, connect_http};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;

/// What the tool returns, and what the client reads back.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
struct Quote {
    symbol: String,
    cents: u64,
}

#[derive(Clone)]
struct Prices;

#[server(name = "prices", version = "1.0.0")]
impl Prices {
    /// The last price of a ticker symbol, in cents.
    #[tool]
    async fn quote(&self, symbol: String) -> McpResult<Json<Quote>> {
        let cents = match symbol.as_str() {
            "ACME" => 12_345,
            "INIT" => 99,
            _ => {
                return Err(McpError::tool_execution_failed(
                    "quote",
                    format!("no symbol `{symbol}`"),
                ));
            }
        };
        Ok(Json(Quote { symbol, cents }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Port 0: the OS picks a free one. The listener is bound before the
    // client connects, so there is no race to wait out.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("http://{}/mcp", listener.local_addr()?);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(Prices.into_server().serve(
        Http::listener(listener).with_config(HttpConfig::new().with_shutdown(shutdown.clone())),
    ));

    let client = connect_http(ClientBuilder::new("http-client-example", "1.0.0"), url).await?;
    println!("connected over {}", client.protocol_version());

    // `call_tool_as` decodes `structuredContent` into your type. Arguments
    // are anything that serializes to a JSON object.
    let quote: Quote = client
        .call_tool_as("quote")
        .arguments(json!({ "symbol": "ACME" }))
        .await?;
    println!("{} is at {} cents", quote.symbol, quote.cents);

    // A tool's own failure is an error here, carrying what the tool said.
    match client
        .call_tool_as::<Quote>("quote")
        .arguments(json!({ "symbol": "NOPE" }))
        .await
    {
        Err(ClientError::ToolError { result, .. }) => {
            println!(
                "the tool said: {}",
                result.text_content().unwrap_or_default()
            );
        }
        other => return Err(format!("expected a tool error, got {other:?}").into()),
    }

    client.close().await;
    shutdown.cancel();
    server.await??;
    Ok(())
}
