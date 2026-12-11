//! Events SEP-2243 mirror headers over Streamable HTTP.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use turbomcp::events::{EventType, EventsExtension};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;
use turbomcp::{CancellationToken, codes};

#[derive(Clone)]
struct EventsHttp;

impl McpServerCore for EventsHttp {
    fn server_info(&self) -> Implementation {
        Implementation::new("events-http", "1.0.0")
    }
}

async fn spawn_server() -> (String, CancellationToken) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let event = EventType::new(
        "deploys",
        "Deployment finished",
        json!({
            "type": "object",
            "properties": {
                "channel": {"type": "string", "x-mcp-header": "Channel"}
            },
            "required": ["channel"]
        }),
        json!({"type": "object"}),
    );
    let extension = EventsExtension::builder().event(event).build().unwrap();
    tokio::spawn(
        EventsHttp
            .into_server()
            .with_extension(Arc::new(extension))
            .serve(Http::listener(listener).with_config(config)),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    (format!("http://{addr}/mcp"), shutdown)
}

fn poll_body(channel: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "events/poll",
        "params": {
            "name": "deploys",
            "arguments": {"channel": channel},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": {"io.modelcontextprotocol/events": {}}
                },
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_validate_mcp_param_mirrors_against_arguments() {
    let (url, shutdown) = spawn_server().await;
    let http = reqwest::Client::new();

    let response = http
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "events/poll")
        .header("Mcp-Name", "deploys")
        .header("Mcp-Param-Channel", "spoofed")
        .json(&poll_body("general"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);

    let response = http
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "events/poll")
        .header("Mcp-Name", "deploys")
        .header("Mcp-Param-Channel", "general")
        .json(&poll_body("general"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["result"]["resultType"], "complete");
    shutdown.cancel();
}
