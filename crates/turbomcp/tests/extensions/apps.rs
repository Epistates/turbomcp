//! MCP Apps end-to-end: the extension is negotiated on stateless and
//! `2025-11-25` wires, shapes tool metadata/visibility, and serves UI
//! resources through ordinary `resources/read`.

use std::sync::Arc;

use turbomcp::apps::{self, AppsExtension, EXTENSION_ID, MIME_TYPE, UiCsp, UiResource};
use turbomcp::client::{Client, ClientBuilder, ConnectMode};
use turbomcp::prelude::*;

#[derive(Clone)]
struct Weather;

#[server(name = "weather", version = "1.0.0")]
impl Weather {
    /// Weather with an interactive dashboard.
    #[tool(ui = "ui://weather/dashboard", visibility(model, app))]
    async fn weather(&self) -> McpResult<String> {
        Ok("sunny".into())
    }

    /// App-only refresh action.
    #[tool(ui = "ui://weather/dashboard", visibility(app))]
    async fn refresh(&self) -> McpResult<String> {
        Ok("refreshed".into())
    }
}

fn extension() -> AppsExtension {
    AppsExtension::new()
        .with_resource(
            UiResource::html(
                "ui://weather/dashboard",
                "Weather dashboard",
                "<!doctype html><html><body>Weather</body></html>",
            )
            .unwrap()
            .with_csp(UiCsp::new().connect_domains(["https://api.example.com"]))
            .with_prefers_border(true),
        )
        .hide_ui_resources(false)
}

async fn connect(mode: ConnectMode, apps_client: bool) -> Client {
    let builder = ClientBuilder::new("weather-host", "1.0.0").with_connect_mode(mode);
    let builder = if apps_client {
        apps::declare(builder)
    } else {
        builder
    };
    turbomcp::testing::connect(
        Weather.into_server().with_extension(Arc::new(extension())),
        builder,
    )
    .await
    .expect("handshake")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateless_apps_client_gets_metadata_resources_and_app_only_tools() {
    let client = connect(ConnectMode::Stateless, true).await;
    assert!(apps::server_supports_apps(&client));

    let tools = client.list_tools().await.expect("tools/list");
    let weather = tools
        .tools
        .iter()
        .find(|tool| tool.name == "weather")
        .expect("model-visible tool");
    let meta = apps::tool_meta(weather)
        .expect("valid metadata")
        .expect("ui metadata");
    assert_eq!(meta.resource_uri.as_deref(), Some("ui://weather/dashboard"));
    assert!(
        apps::tool_meta(
            tools
                .tools
                .iter()
                .find(|tool| tool.name == "refresh")
                .expect("app-only tool remains listable to an Apps host")
        )
        .unwrap()
        .unwrap()
        .is_app_only()
    );

    let resources = client.list_resources().await.expect("resources/list");
    let resource = resources
        .resources
        .iter()
        .find(|resource| resource.uri == "ui://weather/dashboard")
        .expect("listed UI resource");
    assert_eq!(resource.mime_type.as_deref(), Some(MIME_TYPE));
    assert!(
        apps::resource_meta(resource)
            .expect("valid resource metadata")
            .is_some()
    );

    let read = client
        .read_resource("ui://weather/dashboard")
        .await
        .expect("resources/read");
    let meta = apps::resource_meta_from_contents(&read.contents[0])
        .expect("valid content metadata")
        .expect("content ui metadata");
    assert_eq!(
        meta.csp.unwrap().connect_domains,
        vec!["https://api.example.com".to_owned()]
    );
    assert_eq!(meta.prefers_border, Some(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_clients_do_not_receive_app_only_tools_or_ui_resources() {
    let client = connect(ConnectMode::Stateless, false).await;
    let tools = client.list_tools().await.expect("tools/list");
    assert!(tools.tools.iter().any(|tool| tool.name == "weather"));
    assert!(!tools.tools.iter().any(|tool| tool.name == "refresh"));

    let resources = client.list_resources().await.expect("resources/list");
    assert!(
        !resources
            .resources
            .iter()
            .any(|resource| resource.uri.starts_with("ui://"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_capability_survives_the_2025_11_25_handshake() {
    let client = connect(ConnectMode::Stateful, true).await;
    assert!(apps::server_supports_apps(&client));
    let tools = client.list_tools().await.expect("tools/list");
    assert!(tools.tools.iter().any(|tool| tool.name == "refresh"));

    let read = client
        .read_resource("ui://weather/dashboard")
        .await
        .expect("legacy resources/read");
    assert!(matches!(
        &read.contents[0],
        turbomcp::neutral::ResourceContents::Text { mime_type, .. }
            if mime_type.as_deref() == Some(MIME_TYPE)
    ));
}

#[test]
fn extension_id_is_the_stable_ui_id() {
    assert_eq!(EXTENSION_ID, "io.modelcontextprotocol/ui");
}
