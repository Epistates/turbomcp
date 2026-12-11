//! WebSocket as a route on the HTTP endpoint: the typed client end to end,
//! the endpoint's guards applied before the upgrade, the `mcp` subprotocol,
//! graceful drain, credential expiry and the connection cap.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsProtocolError, Message};
use turbomcp::client::{ClientBuilder, ConnectMode, WebSocketClientTransport, connect_websocket};
use turbomcp::http::{Http, HttpConfig, WebSocketConfig};
use turbomcp::prelude::*;
use turbomcp::{AuthDecision, AuthFuture, CancellationToken, HttpAuthenticator, Identity};

/// Set when `slow` finishes, so a test can tell whether serving returned
/// before or after it.
static SLOW_FINISHED: AtomicBool = AtomicBool::new(false);

/// How many `linger` calls are running now.
static LINGERING: AtomicUsize = AtomicUsize::new(0);

/// Counts one running `linger` call for as long as it lives.
struct Lingering;

impl Lingering {
    fn enter() -> Self {
        LINGERING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Lingering {
    fn drop(&mut self) {
        LINGERING.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Srv;

#[server(name = "ws-srv", version = "1.0.0")]
impl Srv {
    /// Echo the message back.
    #[tool]
    async fn echo(&self, msg: String) -> String {
        msg
    }

    /// Who the connection authenticated as.
    #[tool]
    async fn whoami(&self, ctx: &CallToolContext) -> String {
        ctx.base
            .identity
            .subject()
            .unwrap_or("anonymous")
            .to_owned()
    }

    /// The bearer token the connection authenticated with, if retained.
    #[tool]
    async fn held_token(&self, ctx: &CallToolContext) -> String {
        ctx.base
            .extensions
            .get::<turbomcp::SubjectToken>()
            .map_or("none", |t| t.secret())
            .to_owned()
    }

    /// Hold a call in flight for a while (`slow` without its flag).
    #[tool]
    async fn nap(&self) -> String {
        tokio::time::sleep(Duration::from_millis(300)).await;
        "rested".into()
    }

    /// Work for a while without ever checking for cancellation.
    #[tool]
    async fn linger(&self) -> String {
        let _running = Lingering::enter();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        "lingered".into()
    }

    /// Finish after a while.
    #[tool]
    async fn slow(&self) -> String {
        tokio::time::sleep(Duration::from_millis(300)).await;
        SLOW_FINISHED.store(true, Ordering::SeqCst);
        "done".into()
    }
}

struct Running {
    url: String,
    shutdown: CancellationToken,
    serving: tokio::task::JoinHandle<Result<(), turbomcp::ProtocolError>>,
}

async fn spawn(config: HttpConfig) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let config = config.with_shutdown(shutdown.clone());
    let serving = tokio::spawn(
        Srv.into_server()
            .serve(Http::listener(listener).with_config(config)),
    );
    Running {
        url: format!("ws://{addr}/ws"),
        shutdown,
        serving,
    }
}

fn with_ws() -> HttpConfig {
    HttpConfig::new().with_websocket(WebSocketConfig::new("/ws"))
}

fn args(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn text(result: &neutral::CallToolResult) -> &str {
    match &result.content[0] {
        neutral::Content::Text { text, .. } => text,
        other => panic!("expected text, got {other:?}"),
    }
}

/// The status a refused upgrade answered with.
async fn refused(request: impl IntoClientRequest + Unpin) -> u16 {
    match tokio_tungstenite::connect_async(request).await {
        Err(WsProtocolError::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("expected an HTTP refusal, got {other}"),
        Ok(_) => panic!("the upgrade was accepted"),
    }
}

/// A stateful client works too: each connection is its own session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_typed_client_works_in_both_modes() {
    let server = spawn(with_ws()).await;
    for mode in [ConnectMode::Stateless, ConnectMode::Stateful] {
        let client = ClientBuilder::new("ws-typed", "1.0.0")
            .with_connect_mode(mode)
            .connect(connect_websocket(&server.url).await.unwrap())
            .await
            .unwrap_or_else(|e| panic!("{mode:?} handshake: {e}"));
        let result = client
            .call_tool("echo")
            .arguments(args(&[("msg", json!("over-ws"))]))
            .await
            .unwrap();
        assert_eq!(text(&result), "over-ws", "{mode:?}");
        client.close().await;
    }
}

/// Browsers and the official SDKs' clients ask for `mcp`, and fail the
/// connection when the server doesn't select it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mcp_subprotocol_is_selected() {
    let server = spawn(with_ws()).await;
    let mut request = server.url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "mcp".parse().unwrap());
    let (_socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "mcp");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_origin_is_refused_before_the_upgrade() {
    let server = spawn(with_ws()).await;
    let mut request = server.url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert_eq!(refused(request).await, 403);
}

/// Allows `Bearer good` as `tester`, with a token that expires `ttl` seconds
/// from now (already expired, when negative).
struct Tokens {
    ttl: Option<i64>,
}

impl HttpAuthenticator for Tokens {
    fn authenticate<'a>(&'a self, authorization: Option<&'a str>) -> AuthFuture<'a> {
        Box::pin(async move {
            if authorization != Some("Bearer good") {
                return AuthDecision::challenge(401, "Bearer realm=\"ws\"".to_owned());
            }
            let mut claims = Map::new();
            if let Some(ttl) = self.ttl {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                claims.insert("exp".into(), json!(now.cast_signed() + ttl));
            }
            AuthDecision::Allow(Identity::bearer("tester", claims))
        })
    }

    fn resource_metadata(&self) -> Value {
        json!({})
    }

    fn retains_token(&self) -> bool {
        true
    }
}

fn authorized(url: &str) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer good".parse().unwrap());
    request
}

/// A bad token is a `401` with its challenge, before the upgrade: the
/// standalone WebSocket server could only close with `1008` after the `101`,
/// which gave a client no way to discover the authorization server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authentication_happens_before_the_upgrade() {
    let server = spawn(with_ws().with_authenticator(Arc::new(Tokens { ttl: None }))).await;
    assert_eq!(refused(server.url.as_str()).await, 401);

    let client = ClientBuilder::new("ws-auth", "1.0.0")
        .connect(
            WebSocketClientTransport::connect(authorized(&server.url))
                .await
                .unwrap(),
        )
        .await
        .unwrap();
    let who = client
        .call_tool("whoami")
        .arguments(Map::new())
        .await
        .unwrap();
    assert_eq!(text(&who), "tester");
    // Retained at the upgrade, for every request on the connection.
    let held = client
        .call_tool("held_token")
        .arguments(Map::new())
        .await
        .unwrap();
    assert_eq!(text(&held), "good");
}

/// An `http::Request` built by hand carries only what its author put on it;
/// the transport adds the upgrade's own headers rather than fail it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_built_by_hand_upgrades() {
    let server = spawn(with_ws().with_authenticator(Arc::new(Tokens { ttl: None }))).await;
    let request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(server.url.as_str())
        .header("authorization", "Bearer good")
        .body(())
        .unwrap();
    let client = ClientBuilder::new("ws-hand", "1.0.0")
        .connect(WebSocketClientTransport::connect(request).await.unwrap())
        .await
        .unwrap();
    let who = client
        .call_tool("whoami")
        .arguments(Map::new())
        .await
        .unwrap();
    assert_eq!(text(&who), "tester");
}

/// A token that expires stops authorizing the connection it opened: the
/// server closes it with `1008`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_credential_closes_the_connection() {
    let server = spawn(with_ws().with_authenticator(Arc::new(Tokens { ttl: Some(1) }))).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(authorized(&server.url))
        .await
        .unwrap();
    let close = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => return frame,
                Some(Ok(_)) => {}
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    })
    .await
    .expect("the connection is closed when the credential expires");
    assert_eq!(close.expect("a close frame").code, CloseCode::Policy);
}

/// One bad frame costs one frame: it is answered, and the connection goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_frame_is_answered_and_the_connection_survives() {
    let server = spawn(with_ws()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(server.url.as_str())
        .await
        .unwrap();
    socket
        .send(Message::text("!!! not json !!!"))
        .await
        .unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["error"]["code"], -32700);

    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "echo", "arguments": { "msg": "still here" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    socket.send(Message::text(call.to_string())).await.unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["result"]["content"][0]["text"], "still here");
}

/// A configured limiter charges every request on the socket, as HTTP charges
/// every POST ("Servers MUST ... rate limit tool invocations"): charging only
/// the upgrade let one connection call tools without limit. One over budget
/// is answered with an error and the wait, and the connection goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rate_limit_applies_to_each_request_not_just_the_upgrade() {
    use std::num::NonZeroU32;
    let one = NonZeroU32::new(1).unwrap();
    let two = NonZeroU32::new(2).unwrap();
    let limited = with_ws().with_rate_limiter(Arc::new(
        turbomcp::GovernorRateLimiter::per_second_burst(one, two),
    ));
    let server = spawn(limited).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(server.url.as_str())
        .await
        .unwrap();
    let call = |id: u64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "echo", "arguments": { "msg": "hi" },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        })
        .to_string()
    };
    // The upgrade took one of the two; this call takes the other.
    socket.send(Message::text(call(1))).await.unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["result"]["content"][0]["text"], "hi");

    socket.send(Message::text(call(2))).await.unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["error"]["message"], "rate limit exceeded");
    assert!(reply["error"]["data"]["retryAfterMs"].as_u64().is_some());

    tokio::time::sleep(Duration::from_millis(1100)).await;
    socket.send(Message::text(call(3))).await.unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(
        reply["result"]["content"][0]["text"], "hi",
        "the budget refills"
    );
}

/// A connection is served with the route's `ServeConfig`: here, one call in
/// flight at a time, so a second while the first runs is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_connection_is_served_with_the_configured_limits() {
    let one_at_a_time = HttpConfig::new().with_websocket(
        WebSocketConfig::new("/ws")
            .with_serve_config(turbomcp::ServeConfig::new().with_max_in_flight(1)),
    );
    let server = spawn(one_at_a_time).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(server.url.as_str())
        .await
        .unwrap();
    let call = |id: u64| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "nap", "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        })
        .to_string()
    };
    socket.send(Message::text(call(1))).await.unwrap();
    socket.send(Message::text(call(2))).await.unwrap();
    let refused = next_json(&mut socket).await;
    assert_eq!(refused["id"], 2, "{refused}");
    assert_eq!(refused["error"]["message"], "server at capacity");
    let answered = next_json(&mut socket).await;
    assert_eq!(answered["result"]["content"][0]["text"], "rested");
}

async fn next_json<S>(socket: &mut S) -> Value
where
    S: futures::Stream<Item = Result<Message, WsProtocolError>> + Unpin,
{
    loop {
        match tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("a reply")
        {
            Some(Ok(Message::Text(text))) => return serde_json::from_str(text.as_str()).unwrap(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_over_the_body_limit_ends_the_connection() {
    let server = spawn(with_ws().with_max_body_bytes(1024)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(server.url.as_str())
        .await
        .unwrap();
    socket
        .send(Message::text("x".repeat(4 * 1024)))
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the server ends the connection");
    assert!(
        !matches!(outcome, Some(Ok(Message::Text(_)))),
        "the oversized message was served: {outcome:?}"
    );
}

/// Shutdown waits for a connection's in-flight call to finish and reach the
/// client. The standalone server returned at once, and the process exited
/// under its draining connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_in_flight_calls() {
    let server = spawn(with_ws()).await;
    let client = ClientBuilder::new("ws-drain", "1.0.0")
        .connect(connect_websocket(&server.url).await.unwrap())
        .await
        .unwrap();
    let call = tokio::spawn(async move { client.call_tool("slow").arguments(Map::new()).await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    server.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), server.serving)
        .await
        .expect("serving returns once drained")
        .unwrap()
        .unwrap();
    assert!(
        SLOW_FINISHED.load(Ordering::SeqCst),
        "serving returned before the in-flight call finished"
    );
    let result = call.await.unwrap().expect("the in-flight call finished");
    assert_eq!(text(&result), "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_past_the_cap_are_refused() {
    let server = spawn(
        HttpConfig::new().with_websocket(WebSocketConfig::new("/ws").with_max_connections(1)),
    )
    .await;
    let (_first, _) = tokio_tungstenite::connect_async(server.url.as_str())
        .await
        .unwrap();
    assert_eq!(refused(server.url.as_str()).await, 503);
}

/// A call its client abandons holds the connection's place under the cap
/// until its handler ends, however the connection ended: dropped mid-call
/// (the server reads the socket end without a close handshake, and gives
/// up on the call at once), or closed cleanly while the call outlasts the
/// drain. Under the default, cooperative cancellation the handler is told
/// and runs on; had the connection given its place back as it ended, a
/// client could open one, start slow calls, drop it and open another, and
/// run more work at once than the cap allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_call_holds_its_connection_slot_until_it_ends() {
    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }
    let linger = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "linger", "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    })
    .to_string();
    for (how, drain) in [
        ("dropped", Duration::from_secs(30)),
        ("closed", Duration::from_millis(100)),
    ] {
        let server = spawn(
            HttpConfig::new().with_drain_timeout(drain).with_websocket(
                WebSocketConfig::new("/ws")
                    .with_max_connections(1)
                    .with_serve_config(
                        turbomcp::ServeConfig::new().with_eof_grace(Duration::from_millis(50)),
                    ),
            ),
        )
        .await;
        let (mut socket, _) = tokio_tungstenite::connect_async(server.url.as_str())
            .await
            .unwrap();
        socket.send(Message::text(linger.clone())).await.unwrap();
        until(&format!("{how}: the call runs"), || {
            LINGERING.load(Ordering::SeqCst) == 1
        })
        .await;
        if how == "closed" {
            socket.close(None).await.unwrap();
        }
        drop(socket);
        // Past the drain: the call is given up on, and its handler runs on.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            LINGERING.load(Ordering::SeqCst),
            1,
            "{how}: the handler runs on"
        );
        assert_eq!(
            refused(server.url.as_str()).await,
            503,
            "{how}: the ended connection still holds its place"
        );

        until(&format!("{how}: the handler ends"), || {
            LINGERING.load(Ordering::SeqCst) == 0
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while tokio_tungstenite::connect_async(server.url.as_str())
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{how}: the place frees once the handler ends"));
    }
}

/// A caller the endpoint can't tell apart from others (anonymous, and served
/// without connect info, so no peer address) is held to the endpoint's
/// connection limit only, as for HTTP streams: a per-client share would be
/// one share for every client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_peer_address_clients_share_only_the_endpoint_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let config = HttpConfig::new().with_websocket(
        WebSocketConfig::new("/ws")
            .with_max_connections(2)
            .with_max_connections_per_client(1),
    );
    let app = axum::Router::new()
        .fallback_service(turbomcp::http::service(Srv.into_server().build(), config));
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (_a, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .unwrap();
    let (_b, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .expect("a second anonymous client, within the endpoint's limit");
    assert_eq!(
        refused(url.as_str()).await,
        503,
        "the endpoint-wide limit still holds"
    );
    serving.abort();
}

/// RFC 6455 §4.2.2: a handshake whose `Sec-WebSocket-Version` the server
/// doesn't speak MUST get "an appropriate HTTP error code (such as 426
/// Upgrade Required) and a |Sec-WebSocket-Version| header field indicating
/// the version(s) the server is capable of understanding", so the client
/// can retry with one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handshake_in_another_version_is_told_which_one() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = spawn(with_ws()).await;
    let addr = server
        .url
        .trim_start_matches("ws://")
        .trim_end_matches("/ws")
        .to_owned();
    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                 Sec-WebSocket-Version: 8\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(
            stream.read(&mut byte).await.unwrap(),
            1,
            "the server hung up"
        );
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 426"), "{head}");
    assert!(head.contains("\r\nsec-websocket-version: 13\r\n"), "{head}");
}

/// A credential its validator still takes past its `exp` (inside a clock-skew
/// allowance) would open a connection that closes at once: the upgrade is
/// refused with `401` instead, so the client gets a new token first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_already_past_its_exp_is_refused_before_the_upgrade() {
    let server = spawn(with_ws().with_authenticator(Arc::new(Tokens { ttl: Some(-20) }))).await;
    assert_eq!(refused(authorized(&server.url)).await, 401);
}
