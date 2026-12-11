//! Real-socket smoke test for [`Http`]: bind an ephemeral port, drive a
//! `tools/call` round-trip with a real HTTP client, then verify graceful
//! shutdown via the cancellation token. The `oneshot` tests cover the handler
//! stack; this covers the bind + accept loop + shutdown glue, and the limits the
//! accept loop enforces before any request exists.

#![cfg(feature = "http-server")]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::{Value, json};
use turbomcp_core::{Implementation, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_service::CancellationToken;
use turbomcp_service::Serve;
use turbomcp_transport_http::{Http, HttpConfig};

#[derive(Clone)]
struct Echo;

impl McpServerCore for Echo {
    fn server_info(&self) -> Implementation {
        Implementation::new("echo", "0.1.0")
    }
}

impl WithTools for Echo {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "shout",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let word = params
            .arguments
            .get("word")
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(neutral::CallToolResult::text(word.to_uppercase()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round_trip_and_graceful_shutdown_over_a_real_socket() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    let shutdown = CancellationToken::new();
    let dispatcher = VersionDispatcher::new(Echo, MethodRouter::new().with_tools());
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let server = tokio::spawn(
        Http::listener(listener)
            .with_config(config)
            .serve(dispatcher),
    );

    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        // The draft envelope requires the mirrored request-metadata headers.
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "shout")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "shout",
                "arguments": { "word": "hello" },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                }
            }
        }))
        .send()
        .await
        .expect("request should reach the server");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["result"]["content"][0]["text"], "HELLO");

    // Ask the server to stop; it should return cleanly.
    shutdown.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server should shut down promptly")
        .unwrap();
    result.expect("the server exits Ok on graceful shutdown");
}

/// Serve `Echo` on an ephemeral port with `config`; the address and the
/// shutdown token.
async fn serve(config: HttpConfig) -> (SocketAddr, CancellationToken) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let dispatcher = VersionDispatcher::new(Echo, MethodRouter::new().with_tools());
    let http = turbomcp_transport_http::Http::listener(listener)
        .with_config(config.with_shutdown(shutdown.clone()));
    tokio::spawn(async move {
        use turbomcp_service::Serve as _;
        let _ = http.serve(dispatcher).await;
    });
    (addr, shutdown)
}

/// Whether the server has closed `stream` (a read returns EOF or an error)
/// within `within`.
async fn closed_within(stream: &mut tokio::net::TcpStream, within: Duration) -> bool {
    use tokio::io::AsyncReadExt as _;
    let mut buf = [0u8; 256];
    loop {
        match tokio::time::timeout(within, stream.read(&mut buf)).await {
            Ok(Ok(0) | Err(_)) => return true,
            Ok(Ok(_)) => {}
            Err(_) => return false,
        }
    }
}

/// A peer that dribbles its headers is cut off at the header-read timeout,
/// and so is one that connects and says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_slow_to_send_headers_is_closed() {
    use tokio::io::AsyncWriteExt as _;
    let (addr, shutdown) =
        serve(HttpConfig::new().with_header_read_timeout(Duration::from_millis(300))).await;

    let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"POST /mcp HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    assert!(
        closed_within(&mut idle, Duration::from_secs(3)).await,
        "idle"
    );
    assert!(
        closed_within(&mut slow, Duration::from_secs(3)).await,
        "slow"
    );
    shutdown.cancel();
}

/// At the connection cap the listener stops accepting: a further client is
/// not served until a connection closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_connection_cap_holds_new_clients_until_one_closes() {
    let (addr, shutdown) = serve(HttpConfig::new().with_max_connections(1)).await;
    let health = |addr: SocketAddr| async move {
        reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body("{}")
            .timeout(Duration::from_millis(500))
            .send()
            .await
    };

    let hog = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        health(addr).await.is_err(),
        "a second connection is not served while the first holds the only slot"
    );
    drop(hog);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(health(addr).await.is_ok(), "served once the slot frees");
    shutdown.cancel();
}

/// A POST on a fresh connection: whether it was served.
async fn served(addr: SocketAddr) -> bool {
    reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body("{}")
        .timeout(Duration::from_millis(500))
        .send()
        .await
        .is_ok()
}

/// The per-IP connection cap holds an ordinary client to its share, but not
/// a trusted proxy, whose connections carry every client behind it: counted
/// as one client, it capped the whole server at the per-IP limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_proxy_is_not_held_to_the_per_ip_connection_cap() {
    let (addr, shutdown) = serve(HttpConfig::new().with_max_connections_per_ip(1)).await;
    let hog = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!served(addr).await, "a client is held to its cap");
    drop(hog);
    shutdown.cancel();

    let (addr, shutdown) = serve(
        HttpConfig::new()
            .with_max_connections_per_ip(1)
            .with_trusted_proxies([std::net::IpAddr::from(Ipv4Addr::LOCALHOST)]),
    )
    .await;
    let _proxied = tokio::net::TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(served(addr).await, "a proxy's connections aren't capped");
    shutdown.cancel();
}

/// An HTTP/2 peer that sends the preface and its settings, then nothing,
/// is closed once it has had no request open for the header-read timeout.
/// hyper has no HTTP/2 idle timeout, and such a peer held its connection
/// slot forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_http2_connection_is_closed() {
    use tokio::io::AsyncWriteExt as _;
    let (addr, shutdown) =
        serve(HttpConfig::new().with_header_read_timeout(Duration::from_millis(300))).await;

    let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
    idle.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();
    // An empty SETTINGS frame: length 0, type 0x4, no flags, stream 0.
    idle.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();
    assert!(
        closed_within(&mut idle, Duration::from_secs(10)).await,
        "an HTTP/2 connection with nothing open is closed"
    );
    shutdown.cancel();
}

/// The idle bound counts only time with no request open: an HTTP/2
/// response streaming for longer than it keeps its connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_http2_connection_with_a_stream_open_is_not_idle() {
    use futures::StreamExt as _;
    let (addr, shutdown) = serve(
        HttpConfig::new()
            .with_header_read_timeout(Duration::from_millis(300))
            .with_sse_keepalive(Duration::from_millis(100)),
    )
    .await;
    let client = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let listen = json!({
        "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
            "notifications": { "toolsListChanged": true },
        }
    });
    let resp = client
        .post(format!("http://{addr}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "subscriptions/listen")
        .json(&listen)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.version(), reqwest::Version::HTTP_2);
    assert_eq!(resp.status(), 200);
    let mut body = resp.bytes_stream();
    // Well past the idle bound, the stream still delivers keep-alives.
    let until = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < until {
        let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("the stream stays open");
        assert!(matches!(chunk, Some(Ok(_))), "the stream ended: {chunk:?}");
    }
    shutdown.cancel();
}

/// A tool that never answers, for calls still running at shutdown.
#[derive(Clone)]
struct Hangs;

impl McpServerCore for Hangs {
    fn server_info(&self) -> Implementation {
        Implementation::new("hangs", "0.1.0")
    }
}

impl WithTools for Hangs {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "hang",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        std::future::pending().await
    }
}

/// `Hangs`, whose listen streams take forever to close at shutdown.
#[derive(Clone)]
struct SlowToClose(turbomcp_server::Server<Hangs>);

impl turbomcp_service::ServerHandle for SlowToClose {
    type Service = <turbomcp_server::Server<Hangs> as turbomcp_service::ServerHandle>::Service;
    type Connection =
        <turbomcp_server::Server<Hangs> as turbomcp_service::ServerHandle>::Connection;

    fn service(&self) -> Self::Service {
        self.0.service()
    }

    fn connection(&self) -> Self::Connection {
        self.0.connection()
    }

    fn supported_versions(&self) -> Vec<turbomcp_core::ProtocolVersion> {
        self.0.supported_versions()
    }

    fn session_terminator(
        &self,
    ) -> Option<std::sync::Arc<dyn turbomcp_service::SessionTerminator>> {
        self.0.session_terminator()
    }

    fn close_subscriptions(
        &self,
        _connection: Option<&turbomcp_core::ConnectionId>,
    ) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// The drain timeout bounds the whole shutdown. Closing the listen streams,
/// draining connections, waiting for calls and waiting for WebSocket
/// connections each got the full timeout, one after another, so a server
/// asked to drain in 2 s took 4 here, and up to four times the timeout in
/// all: past an orchestrator's grace period, it was killed mid-drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_takes_the_drain_timeout_in_all() {
    use turbomcp_service::ServerHandle as _;
    const DRAIN: Duration = Duration::from_secs(2);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let server = SlowToClose(turbomcp_server::Server::new(VersionDispatcher::new(
        Hangs,
        MethodRouter::new().with_tools(),
    )));
    assert!(server.session_terminator().is_some());
    let serving = tokio::spawn(
        Http::listener(listener)
            .with_config(
                HttpConfig::new()
                    .with_shutdown(shutdown.clone())
                    .with_drain_timeout(DRAIN),
            )
            .serve(server),
    );

    // A session, and a call on it that will still be running at shutdown:
    // its client gives up, and a session's call runs on.
    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();
    let init = client
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), 200);
    let sid = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let call = client
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "hang", "arguments": {} }
        }))
        .timeout(Duration::from_millis(300))
        .send()
        .await;
    assert!(call.is_err(), "the call never answers");

    let started = std::time::Instant::now();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(30), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .expect("and exits Ok");
    let took = started.elapsed();
    // Two phases here wait out the timeout: closing the listen streams, and
    // the call. Generous on top, for a loaded machine.
    assert!(took >= DRAIN - Duration::from_millis(200), "{took:?}");
    assert!(took < DRAIN + Duration::from_millis(1500), "{took:?}");
}
