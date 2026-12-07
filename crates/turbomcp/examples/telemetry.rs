//! Traces and metrics for every request, exported over OTLP.
//!
//! `TelemetryLayer` is RPC middleware: a span per request (named the way the
//! OpenTelemetry MCP conventions say, with the caller's W3C trace context
//! from `_meta` as its parent, and arguments left out) and the
//! `mcp.server.operation.duration` histogram. `init_otlp` installs the
//! exporters and a `tracing` subscriber that writes to stderr.
//!
//! Start a collector (any OTLP endpoint; Jaeger's all-in-one image works),
//! then run the server under a client:
//!
//! ```text
//! cargo run -p turbomcp --example telemetry --features otlp
//! ```
//!
//! `OTEL_EXPORTER_OTLP_ENDPOINT` and `OTEL_EXPORTER_OTLP_PROTOCOL` choose the
//! collector, as for any OpenTelemetry SDK.

use std::sync::Arc;

use turbomcp::prelude::*;
use turbomcp::telemetry::{OtlpConfig, TelemetryLayer, init_otlp};

#[derive(Clone)]
struct Weather;

#[server(name = "weather", version = "1.0.0")]
impl Weather {
    /// Today's forecast for a city.
    #[tool]
    async fn forecast(&self, city: String) -> String {
        tracing::info!(%city, "looking up the forecast");
        format!("Sunny in {city}")
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Hold the guard for the life of the process: dropping it flushes what
    // is still buffered.
    let _telemetry = init_otlp(OtlpConfig::new("weather"))?;

    let telemetry = TelemetryLayer::new();
    Weather
        .into_server()
        // Session metrics (how long a session lasted, how it ended) come
        // from the same layer, as a session observer.
        .with_session_observer(Arc::new(telemetry.clone()))
        .layer(telemetry)
        .serve(stdio())
        .await?;
    Ok(())
}
