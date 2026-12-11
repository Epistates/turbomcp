//! The typed [`Client`] drives a macro `#[server]` over
//! **Streamable HTTP** (real socket), both protocol versions. The same neutral
//! API as the stdio test — only the transport differs — proving the HTTP client
//! transport (POST + SSE + session-header capture) round-trips against the
//! dual-stack HTTP server.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::{Map, json};
use turbomcp::CancellationToken;
use turbomcp::client::{Client, ClientBuilder, ConnectMode, connect_http};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;
use turbomcp_core::ProtocolVersion;

#[derive(Clone)]
struct Demo;

#[server(name = "demo", version = "1.0.0")]
impl Demo {
    /// Shout a word back, upper-cased.
    #[tool(description = "Shout a word")]
    async fn shout(&self, word: String) -> McpResult<String> {
        Ok(word.to_uppercase())
    }

    /// Work for a while without a word, then answer.
    #[tool(description = "A slow build")]
    async fn build(&self) -> McpResult<String> {
        tokio::time::sleep(Duration::from_millis(600)).await;
        Ok("built".to_string())
    }

    /// A fixed greeting resource.
    #[resource("demo://greeting")]
    async fn greeting(&self) -> McpResult<String> {
        Ok("hello there".to_string())
    }
}

/// Spawn the dual-stack HTTP server on an ephemeral port; return its `/mcp` URL
/// and the shutdown token.
async fn spawn_server() -> (String, CancellationToken) {
    spawn_server_with(HttpConfig::new()).await
}

async fn spawn_server_with(config: HttpConfig) -> (String, CancellationToken) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    let shutdown = CancellationToken::new();
    let config = config.with_shutdown(shutdown.clone());
    tokio::spawn(
        Demo.into_server()
            .serve(Http::listener(listener).with_config(config)),
    );
    // Give the listener a moment to bind.
    tokio::time::sleep(Duration::from_millis(100)).await;
    (format!("http://{addr}/mcp"), shutdown)
}

async fn exercise(client: &Client) {
    assert_eq!(client.server_info().map(|i| i.name.as_str()), Some("demo"));
    // `ping` exists only through `2025-11-25`; `2026-07-28` removed it.
    match client.protocol_version() {
        &ProtocolVersion::V2026_07_28 => {
            client.ping().await.expect_err("ping is gone on 2026-07-28");
        }
        _ => client.ping().await.expect("ping"),
    }

    let tools = client.list_tools().await.expect("list_tools");
    assert!(tools.tools.iter().any(|t| t.name == "shout"));

    let mut args = Map::new();
    args.insert("word".into(), json!("hi"));
    let result = client
        .call_tool("shout")
        .arguments(args)
        .await
        .expect("call_tool");
    assert!(matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "HI"));

    let read = client
        .read_resource("demo://greeting")
        .await
        .expect("read_resource");
    assert!(
        matches!(&read.contents[0], neutral::ResourceContents::Text { text, .. } if text == "hello there")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modern_over_http() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(
        ClientBuilder::new("c", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        &url,
    )
    .await
    .expect("connect modern");
    assert_eq!(client.protocol_version(), &ProtocolVersion::V2026_07_28);
    exercise(&client).await;
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_over_http() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(
        ClientBuilder::new("c", "1.0.0").with_connect_mode(ConnectMode::Stateful),
        &url,
    )
    .await
    .expect("connect legacy");
    assert_eq!(client.protocol_version(), &ProtocolVersion::V2025_11_25);
    exercise(&client).await;
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_over_http_resolves_to_modern() {
    let (url, shutdown) = spawn_server().await;
    let client = connect_http(ClientBuilder::new("c", "1.0.0"), &url)
        .await
        .expect("connect auto");
    assert_eq!(client.protocol_version(), &ProtocolVersion::V2026_07_28);
    exercise(&client).await;
    shutdown.cancel();
}

/// Over Streamable HTTP each subscription is its own POST stream; a server
/// shutting down closes it with a response on that stream, which the handle
/// reports as a graceful close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_over_http_ends_gracefully_at_shutdown() {
    let (url, shutdown) = spawn_server().await;
    let client = ClientBuilder::new("http-listener", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(turbomcp::client::HttpClientTransport::new(&url).unwrap())
        .await
        .expect("connect");
    let mut sub = client
        .listen(neutral::SubscriptionFilter::all_list_changed())
        .await
        .expect("listen");
    shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(10), sub.next())
        .await
        .expect("the subscription ends");
    assert!(ended.is_none());
    assert_eq!(sub.end(), Some(turbomcp::client::SubscriptionEnd::Closed));
}

/// A tool slower than the server's request deadline, emitting nothing, still
/// answers: the response turns into a stream and the client waits on it.
/// Before, the server answered `504` at the deadline and cancelled the tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_slower_than_the_request_deadline_answers() {
    let (url, shutdown) = spawn_server_with(
        HttpConfig::new()
            .with_request_timeout(Duration::from_millis(300))
            .with_sse_upgrade_after(Duration::from_millis(50)),
    )
    .await;
    for mode in [ConnectMode::Stateless, ConnectMode::Stateful] {
        let client = connect_http(
            ClientBuilder::new("c", "1.0.0").with_connect_mode(mode),
            &url,
        )
        .await
        .expect("connect");
        let result = client
            .call_tool("build")
            .arguments(Map::new())
            .await
            .expect("build");
        assert_eq!(result.text_content().as_deref(), Some("built"), "{mode:?}");
    }
    shutdown.cancel();
}
