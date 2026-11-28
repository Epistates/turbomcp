//! Facade smoke tests for the `telemetry` (and `otlp` / `client`) feature wiring.

use std::sync::Arc;

use turbomcp::prelude::*;
use turbomcp::telemetry::{
    MetricsLayer, RedactionKey, ResourceUriPolicy, SpanPolicy, TraceContextLayer, extract_context,
    inject_context,
};

#[derive(Clone)]
struct EchoServer;

#[server(name = "echo-telemetry", version = "1.0.0")]
impl EchoServer {
    #[tool(description = "Echo text")]
    async fn echo(&self, text: String) -> String {
        text
    }
}

#[test]
fn telemetry_trace_propagation_and_redaction_via_facade() {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "traceparent".into(),
        serde_json::json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
    );
    let cx = extract_context(&meta);
    let mut out = serde_json::Map::new();
    inject_context(&cx, &mut out);
    assert!(out.contains_key("traceparent"));

    let key = RedactionKey::new([7u8; 32]);
    let redacted = key.redact("sub", "alice@example.com");
    assert!(redacted.starts_with("sub:"));
    assert!(!redacted.contains("alice"));

    let policy = SpanPolicy::default()
        .with_redaction_key(key)
        .with_resource_uri_policy(ResourceUriPolicy::Sanitized)
        .with_baggage_extraction(false);
    let _layer = TraceContextLayer::with_policy(policy);
}

#[cfg(feature = "client")]
#[tokio::test]
async fn telemetry_layers_compose_on_server_and_client_via_facade() {
    let metrics = MetricsLayer::new();
    let server = EchoServer
        .into_server()
        .with_session_observer(Arc::new(metrics.clone()))
        .layer(TraceContextLayer::new())
        .layer(metrics);

    let client = turbomcp::testing::connect(
        server,
        turbomcp::client::ClientBuilder::new("telemetry-client", "1.0.0")
            .with_observer(Arc::new(turbomcp::telemetry::ClientTelemetry::new())),
    )
    .await
    .expect("connect");

    let mut args = serde_json::Map::new();
    args.insert("text".into(), serde_json::json!("hello"));
    let res = client.call_tool("echo", args).await.expect("call_tool");
    assert_eq!(res.text_content().as_deref(), Some("hello"));
    client.close().await;
}
