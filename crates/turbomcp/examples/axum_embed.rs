//! The MCP endpoint mounted inside an axum app of your own.
//!
//! `turbomcp::http::service` builds the endpoint as a `tower` service without
//! binding a socket. Mount it with `Router::fallback_service` (it routes
//! `/mcp` and the discovery paths itself) beside your own routes:
//!
//! ```text
//! cargo run -p turbomcp --example axum_embed --features http
//! curl http://127.0.0.1:8080/health
//! ```

use axum::Router;
use axum::routing::get;
use turbomcp::http::HttpConfig;
use turbomcp::prelude::*;
use turbomcp::{CancellationToken, ServerHandle as _};

#[derive(Clone)]
struct Clock;

#[server(name = "clock", version = "1.0.0")]
impl Clock {
    /// Seconds since the Unix epoch.
    #[tool]
    async fn now(&self) -> McpResult<u64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .map_err(|e| McpError::internal(e.to_string()))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let shutdown = CancellationToken::new();
    // Keep the built server: it closes `subscriptions/listen` streams at
    // shutdown, which `Http` would otherwise do for you.
    let server = Clock.into_server().into_runtime();
    let mcp = turbomcp::http::service(
        server.clone(),
        HttpConfig::new().with_shutdown(shutdown.clone()),
    );
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .fallback_service(mcp);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    eprintln!("MCP at http://127.0.0.1:8080/mcp, health at /health (ctrl-c to stop)");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            server.close_subscriptions(None).await;
            shutdown.cancel();
        })
        .await?;
    Ok(())
}
