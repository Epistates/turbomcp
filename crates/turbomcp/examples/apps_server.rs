//! MCP Apps (`io.modelcontextprotocol/ui`) without hand-written `_meta`.
//!
//! The `ui` and `visibility` tool attributes emit neutral `_meta.ui` metadata;
//! `AppsExtension` serves the HTML resource and gates app-only tools on the
//! host's negotiated MIME support.
//!
//! ```text
//! cargo run -p turbomcp --example apps_server --features ext-apps
//! ```

use std::sync::Arc;

use turbomcp::apps::{AppsExtension, Permission, UiCsp, UiPermissions, UiResource};
use turbomcp::prelude::*;

#[derive(Clone)]
struct Weather;

#[server(name = "weather-app", version = "1.0.0")]
impl Weather {
    /// Current weather, rendered by the dashboard app when the host supports it.
    #[tool(ui = "ui://weather/dashboard", visibility(model, app))]
    async fn weather(&self, city: String) -> McpResult<String> {
        Ok(format!("{city}: sunny, 22°C"))
    }

    /// Refresh data from inside the app; hidden from model-only clients.
    #[tool(ui = "ui://weather/dashboard", visibility(app))]
    async fn refresh(&self) -> McpResult<String> {
        Ok("refreshed".into())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dashboard = UiResource::html(
        "ui://weather/dashboard",
        "Weather dashboard",
        "<!doctype html><html><body><main id=\"app\">Weather</main></body></html>",
    )?
    .with_description("Interactive weather and refresh controls")
    .with_csp(UiCsp::new().connect_domains(["https://api.weather.example"]))
    .with_permissions(UiPermissions::new().with(Permission::ClipboardWrite, true))
    .with_prefers_border(true);

    Weather
        .into_server()
        .with_extension(Arc::new(AppsExtension::new().with_resource(dashboard)))
        .serve(stdio())
        .await?;
    Ok(())
}
