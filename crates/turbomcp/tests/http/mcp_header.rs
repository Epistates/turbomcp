//! The `#[mcp_header]` round-trip (SEP-2243, current semantics). A tool
//! parameter marked `#[mcp_header]` mirrors to an `Mcp-Param-*` HTTP header;
//! the server **validates** the mirror against the body (never sources
//! arguments from headers — a mismatch is `400` + `-32020`). Proven three
//! ways:
//!  1. a raw client whose mirror header contradicts the body is rejected;
//!  2. a raw client whose mirror header matches the body is served;
//!  3. the typed `Client`, which (after `list_tools` learns the schema mark)
//!     transparently mirrors the param to a header on `call_tool`.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::{Map, Value, json};
use turbomcp::client::{ClientBuilder, ConnectMode, connect_http};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;
use turbomcp::{CancellationToken, codes};

#[derive(Clone)]
struct Geo;

#[server(name = "geo", version = "1.0.0")]
impl Geo {
    /// Locate a city within a region; `region` rides an HTTP header.
    #[tool(description = "Locate a city")]
    async fn locate(&self, city: String, #[mcp_header] region: String) -> McpResult<String> {
        Ok(format!("{city}@{region}"))
    }

    /// `zone` is optional, so its schema type is `["string", "null"]`.
    #[tool(description = "Locate a city, zone optional")]
    async fn locate_in(
        &self,
        city: String,
        #[mcp_header] zone: Option<String>,
    ) -> McpResult<String> {
        Ok(format!(
            "{city}@{}",
            zone.unwrap_or_else(|| "anywhere".into())
        ))
    }

    /// Any integer up to 64 bits can ride a header.
    #[tool(description = "Find a shard")]
    async fn shard(&self, #[mcp_header] id: u64) -> String {
        format!("shard {id}")
    }
}

async fn spawn_server() -> (String, CancellationToken) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    tokio::spawn(
        Geo.into_server()
            .serve(Http::listener(listener).with_config(config)),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    (format!("http://{addr}/mcp"), shutdown)
}

fn call_body(region: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "locate",
            "arguments": { "city": "SF", "region": region },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_validates_mirror_headers_against_the_body() {
    let (url, shutdown) = spawn_server().await;
    let http = reqwest::Client::new();

    // A mirror header contradicting the body argument is a HeaderMismatch:
    // 400 + -32020. Headers are validation mirrors — never argument sources.
    let resp = http
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "locate")
        .header("Mcp-Param-region", "spoofed")
        .json(&call_body("us-west"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);

    // A matching mirror is served normally.
    let resp = http
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "locate")
        .header("Mcp-Param-region", "us-west")
        .json(&call_body("us-west"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["content"][0]["text"], "SF@us-west");
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_client_mirrors_marked_param_to_header() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(
        ClientBuilder::new("c", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        &url,
    )
    .await
    .expect("connect");

    // list_tools teaches the client that `region` is a #[mcp_header] param.
    let tools = client.list_tools().await.expect("list_tools");
    assert!(tools.tools.iter().any(|t| t.name == "locate"));

    // call_tool now mirrors `region` to Mcp-Param-region (value also in body);
    // the server merge + handler produce the combined result.
    let mut args = Map::new();
    args.insert("city".into(), json!("SF"));
    args.insert("region".into(), json!("us-west"));
    let result = client
        .call_tool("locate")
        .arguments(args)
        .await
        .expect("call_tool");
    assert!(
        matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "SF@us-west")
    );
    shutdown.cancel();
}

/// An optional `#[mcp_header]` parameter renders as a nullable type, which
/// the client used to reject as a non-primitive, so TurboMCP's own tool
/// vanished from its own client's `list_tools`. It's kept, and mirrored when
/// present.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_optional_header_param_is_listed_and_mirrored() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(
        ClientBuilder::new("c", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        &url,
    )
    .await
    .expect("connect");

    let tools = client.list_tools().await.expect("list_tools");
    assert!(tools.tools.iter().any(|t| t.name == "locate_in"));

    let mut args = Map::new();
    args.insert("city".into(), json!("SF"));
    args.insert("zone".into(), json!("west"));
    let result = client
        .call_tool("locate_in")
        .arguments(args)
        .await
        .expect("mirrored");
    assert!(matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "SF@west"));

    let mut args = Map::new();
    args.insert("city".into(), json!("SF"));
    let result = client
        .call_tool("locate_in")
        .arguments(args)
        .await
        .expect("omitted");
    assert!(
        matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "SF@anywhere")
    );
    shutdown.cancel();
}

/// A `u64` header parameter is mirrored and arrives intact up to the safe
/// integer range a header can carry; past it the arguments are invalid (the
/// schema says so), not a "missing header".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_64_bit_header_param_round_trips_within_the_safe_range() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(
        ClientBuilder::new("c", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        &url,
    )
    .await
    .expect("connect");
    let tools = client.list_tools().await.expect("list_tools");
    let shard = tools.tools.iter().find(|t| t.name == "shard").unwrap();
    let max_safe: u64 = (1 << 53) - 1;
    assert_eq!(
        shard.input_schema["properties"]["id"]["maximum"],
        json!(max_safe)
    );
    let call = |id: u64| {
        let mut args = Map::new();
        args.insert("id".into(), json!(id));
        client.call_tool("shard").arguments(args)
    };
    let result = call(max_safe).await.expect("call_tool");
    assert_eq!(
        result.text_content().as_deref(),
        Some(format!("shard {max_safe}").as_str())
    );
    let refused = call(u64::MAX).await;
    let text = match refused {
        Ok(r) => {
            assert!(r.is_error, "{r:?}");
            r.text_content().unwrap_or_default()
        }
        Err(e) => e.to_string(),
    };
    assert!(text.contains("2^53"), "{text}");
    shutdown.cancel();
}
