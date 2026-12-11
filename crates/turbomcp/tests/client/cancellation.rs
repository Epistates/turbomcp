//! Cancellation, end to end across both halves.
//!
//! A cancelled request fires its token and is never answered (cancellation
//! spec: "stop processing … not send a response for the cancelled
//! request"). What the handler gets is the server's choice: by default
//! (`Cancellation::Cooperative`) it is told, through `ctx.base.cancellation`,
//! and stops its own way, cleanup included; under `Cancellation::Abort` it
//! is dropped at its next `.await`. These tests pin both, on every way a
//! request is abandoned: a TurboMCP client's `notifications/cancelled`, its
//! timeout, a dropped call, and an HTTP client disconnecting.
//!
//! The tool records what it got to: it entered, whether it noticed the
//! cancellation, whether its future was dropped, and that it never reached
//! its last line.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Map;
use tokio::io::{BufReader, split};
use turbomcp::client::{Client, ClientBuilder, ClientError, ConnectMode};
use turbomcp::prelude::*;
use turbomcp::{Cancellation, LegacySessionAdapter, SerdeJsonCodec, serve};
use turbomcp_service::io::LineTransport;

/// What the tool got to before it stopped.
#[derive(Default)]
struct Marks {
    entered: AtomicBool,
    noticed: AtomicBool,
    dropped: AtomicBool,
    finished: AtomicBool,
}

impl Marks {
    fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }
    fn noticed(&self) -> bool {
        self.noticed.load(Ordering::SeqCst)
    }
    fn dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }
    fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }
}

/// Records that the handler future was dropped rather than run to completion.
struct DropMark(Arc<Marks>);

impl Drop for DropMark {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Slow {
    marks: Arc<Marks>,
}

#[server(name = "slow", version = "1.0.0")]
impl Slow {
    /// Sleep far longer than any caller will wait, watching for
    /// cancellation.
    #[tool(description = "Block until cancelled")]
    async fn block(&self, ctx: &CallToolContext) -> McpResult<String> {
        self.marks.entered.store(true, Ordering::SeqCst);
        // Dropped when this future is: at the end, or wherever the
        // dispatcher drops it under `Cancellation::Abort`.
        let _mark = DropMark(Arc::clone(&self.marks));
        tokio::select! {
            () = ctx.base.cancellation.cancelled() => {
                self.marks.noticed.store(true, Ordering::SeqCst);
                Err(McpError::internal("cancelled"))
            }
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                self.marks.finished.store(true, Ordering::SeqCst);
                Ok("the caller waited it out".into())
            }
        }
    }
}

/// A tool that never looks at its token: it sleeps in steps, ignoring
/// cancellation, for `steps` × 50 ms.
#[derive(Clone)]
struct Oblivious {
    marks: Arc<Marks>,
    steps: u32,
}

#[server(name = "oblivious", version = "1.0.0")]
impl Oblivious {
    #[tool(description = "Work without ever checking for cancellation")]
    async fn grind(&self) -> McpResult<String> {
        self.marks.entered.store(true, Ordering::SeqCst);
        let _mark = DropMark(Arc::clone(&self.marks));
        for _ in 0..self.steps {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.marks.finished.store(true, Ordering::SeqCst);
        Ok("done".into())
    }
}

/// [`connect`] for an [`Oblivious`] server with the given cancellation grace.
async fn connect_oblivious(steps: u32, grace: Option<Duration>) -> (Client, Arc<Marks>) {
    let marks = Arc::new(Marks::default());
    let server = Oblivious {
        marks: Arc::clone(&marks),
        steps,
    };
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    tokio::spawn(serve(
        transport,
        LegacySessionAdapter::new(server.into_server().with_cancellation_grace(grace).build()),
    ));
    let (c_rd, c_wr) = split(client_io);
    let client_transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("canceller", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_timeout(Duration::from_millis(300))
        .connect(client_transport)
        .await
        .expect("handshake succeeds");
    (client, marks)
}

/// Spawn the server (the stack `run_stdio` wires) on one end of a duplex pipe
/// and connect a typed client with `request_timeout` on the other.
async fn connect(
    mode: ConnectMode,
    request_timeout: Duration,
    cancellation: Cancellation,
) -> (Client, Arc<Marks>) {
    let marks = Arc::new(Marks::default());
    let server = Slow {
        marks: Arc::clone(&marks),
    };

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    tokio::spawn(serve(
        transport,
        LegacySessionAdapter::new(server.into_server().with_cancellation(cancellation).build()),
    ));

    let (c_rd, c_wr) = split(client_io);
    let client_transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("canceller", "1.0.0")
        .with_connect_mode(mode)
        .with_timeout(request_timeout)
        .connect(client_transport)
        .await
        .expect("handshake succeeds");
    (client, marks)
}

/// How long a caller waits before giving up. Generous next to the microseconds
/// a duplex pipe actually needs, because the assertions below require the tool
/// to have *started* — under a loaded or instrumented CI runner a tight budget
/// races the dispatch itself, and the margin costs nothing when things pass.
/// The client-wide timeout also bounds the handshake, which a loaded macOS
/// runner has taken more than 500 ms to finish.
const GIVE_UP_AFTER: Duration = Duration::from_secs(2);

/// Give the cancellation time to cross the wire and unwind the handler.
/// Returns as soon as it has, so the budget is only ever paid by a failure.
async fn settle(marks: &Marks) {
    for _ in 0..250 {
        if marks.dropped() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn assert_cancelled_server_side(marks: &Marks, cancellation: Cancellation) {
    settle(marks).await;
    assert!(marks.entered(), "the tool should have started");
    assert!(
        marks.dropped(),
        "the handler must have stopped, not be left running for 30s"
    );
    assert!(
        !marks.finished(),
        "a cancelled handler must not run to completion"
    );
    match cancellation {
        Cancellation::Cooperative => assert!(
            marks.noticed(),
            "cooperatively, the handler is told and stops its own way"
        ),
        _ => assert!(
            !marks.noticed(),
            "under Abort the handler is dropped before it can notice"
        ),
    }
}

const BOTH: [Cancellation; 2] = [Cancellation::Cooperative, Cancellation::Abort];

/// The client's own timeout elapses: it gives up *and* says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_timeout_stops_the_server_handler() {
    for cancellation in BOTH {
        let (client, marks) = connect(ConnectMode::Stateless, GIVE_UP_AFTER, cancellation).await;
        let result = client.call_tool("block").arguments(Map::new()).await;
        assert!(
            matches!(result, Err(ClientError::Timeout)),
            "expected Timeout, got {result:?}"
        );
        assert_cancelled_server_side(&marks, cancellation).await;
    }
}

/// The caller abandons the future instead — no error is ever returned, so the
/// only thing that can stop the server is the client noticing the drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_call_stops_the_server_handler() {
    for cancellation in BOTH {
        let (client, marks) = connect(
            ConnectMode::Stateless,
            Duration::from_secs(60),
            cancellation,
        )
        .await;
        let abandoned = tokio::time::timeout(
            GIVE_UP_AFTER,
            client.call_tool("block").arguments(Map::new()),
        )
        .await;
        assert!(
            abandoned.is_err(),
            "the caller's deadline should fire first"
        );
        assert_cancelled_server_side(&marks, cancellation).await;
    }
}

/// Cancellation is transport- and revision-independent: the legacy handshake
/// reaches the same in-flight registry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_works_on_the_legacy_path_too() {
    for cancellation in BOTH {
        let (client, marks) = connect(ConnectMode::Stateful, GIVE_UP_AFTER, cancellation).await;
        let result = client.call_tool("block").arguments(Map::new()).await;
        assert!(
            matches!(result, Err(ClientError::Timeout)),
            "expected Timeout, got {result:?}"
        );
        assert_cancelled_server_side(&marks, cancellation).await;
    }
}

/// A cancelled request must not also be answered. The client stays usable and
/// correlation is intact: the next call gets its own answer, not the ghost of
/// the abandoned one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_request_is_never_answered() {
    let (client, marks) = connect(
        ConnectMode::Stateless,
        GIVE_UP_AFTER,
        Cancellation::default(),
    )
    .await;
    assert!(
        client
            .call_tool("block")
            .arguments(Map::new())
            .await
            .is_err()
    );
    assert_cancelled_server_side(&marks, Cancellation::default()).await;

    // `tools/list` is answered normally, proving the abandoned id left the
    // pending table without stranding the connection.
    let tools = client.list_tools().await.expect("the client still works");
    assert_eq!(tools.tools.len(), 1);
}

// ---- Streamable HTTP ---------------------------------------------------------

/// Over HTTP the cancellation signal is the transport's, not a message:
/// "closing the SSE response stream is the cancellation signal. The server
/// **MUST** treat a client disconnect as cancellation of that request."
///
/// This is what makes `notifications/cancelled` unnecessary there — and it is
/// worth pinning, because it holds for a structural reason that is easy to
/// refactor away: the in-flight call future is *moved into* the response body,
/// so hyper dropping the body drops the call.
#[cfg(feature = "http")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http_disconnect_cancels_the_request() {
    use std::net::{Ipv4Addr, SocketAddr};

    use turbomcp::CancellationToken;
    use turbomcp::http::{Http, HttpConfig};

    let marks = Arc::new(Marks::default());
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    let shutdown = CancellationToken::new();
    let server = Slow {
        marks: Arc::clone(&marks),
    };
    tokio::spawn(server.into_server().serve(
        Http::listener(listener).with_config(HttpConfig::new().with_shutdown(shutdown.clone())),
    ));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let url = format!("http://{addr}/mcp");
    let http = reqwest::Client::new();

    // Stateless (2026-07-28) needs no handshake: one POST is the whole call.
    let call = http
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28")
        // SEP-2243: the draft mirrors the method (and the tool name) into
        // headers so a proxy can route without parsing the body.
        .header("mcp-method", "tools/call")
        .header("mcp-name", "block")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "block", "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        }))
        .send();

    // Abandon the POST mid-flight: hyper drops the connection, which is the
    // signal. Nothing is sent to say so.
    let abandoned = tokio::time::timeout(GIVE_UP_AFTER, call).await;
    if let Ok(resp) = abandoned {
        let resp = resp.expect("request sent");
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        panic!("expected the call to block; got {status}: {body}");
    }

    settle(&marks).await;
    assert!(marks.entered(), "the tool should have started");
    assert!(
        marks.dropped(),
        "a client disconnect MUST cancel the request it was waiting on"
    );
    assert!(!marks.finished());
    assert!(
        marks.noticed(),
        "cooperatively, a disconnect fires the token rather than cutting the handler off"
    );
    shutdown.cancel();
}

/// The same abandonment, made through the typed client rather than by hand.
///
/// This is the case a user actually hits, and it is the one that pins the two
/// signals together: the client's `notifications/cancelled` arrives on a POST
/// of its own, and the server keys in-flight requests by the POST they came in
/// on, so the notification alone cannot reach the handler. What stops it is the
/// transport dropping the abandoned request's response body.
#[cfg(all(feature = "http-server", feature = "http-client"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_http_client_timing_out_stops_the_server_handler() {
    use std::net::{Ipv4Addr, SocketAddr};

    use turbomcp::CancellationToken;
    use turbomcp::client::connect_http;
    use turbomcp::http::{Http, HttpConfig};

    let marks = Arc::new(Marks::default());
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();

    let shutdown = CancellationToken::new();
    let server = Slow {
        marks: Arc::clone(&marks),
    };
    tokio::spawn(server.into_server().serve(
        Http::listener(listener).with_config(HttpConfig::new().with_shutdown(shutdown.clone())),
    ));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let client = connect_http(
        ClientBuilder::new("canceller", "1.0.0")
            .with_connect_mode(ConnectMode::Stateless)
            .with_timeout(GIVE_UP_AFTER),
        &format!("http://{addr}/mcp"),
    )
    .await
    .expect("connect over http");

    let result = client.call_tool("block").arguments(Map::new()).await;
    assert!(
        matches!(result, Err(ClientError::Timeout)),
        "expected Timeout, got {result:?}"
    );

    assert_cancelled_server_side(&marks, Cancellation::default()).await;
    shutdown.cancel();
}

/// Cooperatively, a handler that never looks at its token has the grace to
/// stop, and is then dropped: on either way a request is abandoned (the
/// client's `notifications/cancelled` when it times out, a call dropped
/// mid-flight). An abandoned request no longer counts against the server's
/// limits, so nothing else would ever stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_that_ignores_its_token_is_stopped_after_the_grace() {
    for dropped_call in [false, true] {
        let (client, marks) = connect_oblivious(600, Some(Duration::from_millis(200))).await;
        if dropped_call {
            let call = tokio::spawn({
                let client = client.clone();
                async move { client.call_tool("grind").arguments(Map::new()).await }
            });
            for _ in 0..100 {
                if marks.entered() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            call.abort();
        } else {
            let timed_out = client.call_tool("grind").arguments(Map::new()).await;
            assert!(timed_out.is_err(), "the client gives up after 300 ms");
        }
        settle(&marks).await;
        assert!(marks.entered(), "the tool should have started");
        assert!(
            marks.dropped(),
            "dropped_call={dropped_call}: the handler must be stopped after its grace, not run for 30 s"
        );
        assert!(!marks.finished(), "dropped_call={dropped_call}");
    }
}

/// With no grace, a cooperatively cancelled handler runs to completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_grace_a_handler_runs_to_completion() {
    let (client, marks) = connect_oblivious(12, None).await;
    let timed_out = client.call_tool("grind").arguments(Map::new()).await;
    assert!(timed_out.is_err(), "the client gives up after 300 ms");
    for _ in 0..100 {
        if marks.finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(marks.finished(), "a handler with no grace runs to its end");
}

/// How many `grind` calls are running now, and the most that ever were.
#[derive(Default)]
struct Gauge {
    running: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

/// Counts one running call for as long as it lives.
struct Running(Arc<Gauge>);

impl Running {
    fn enter(gauge: &Arc<Gauge>) -> Self {
        let now = gauge.running.fetch_add(1, Ordering::SeqCst) + 1;
        gauge.most.fetch_max(now, Ordering::SeqCst);
        Self(Arc::clone(gauge))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct Grinder(Arc<Gauge>);

#[server(name = "grinder", version = "1.0.0")]
impl Grinder {
    /// Work for a while without ever checking for cancellation.
    #[tool]
    async fn grind(&self) -> String {
        let _running = Running::enter(&self.0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        "done".into()
    }
}

/// Serve a fresh [`Grinder`] over a pipe limited to `LIMIT` calls in flight
/// (and `call_timeout`, if any), make six calls ending each by `end`, and
/// say how many ran at once at most.
async fn most_at_once(call_timeout: Option<Duration>, give_up: Option<Duration>) -> usize {
    let gauge = Arc::new(Gauge::default());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let pipe = turbomcp::Pipe::new(LineTransport::new(
        BufReader::new(s_rd),
        s_wr,
        SerdeJsonCodec,
    ))
    .with_config(turbomcp::ServeConfig::new().with_max_in_flight(LIMIT));
    let mut server = Grinder(Arc::clone(&gauge)).into_server();
    if let Some(limit) = call_timeout {
        server = server.with_call_timeout(limit);
    }
    tokio::spawn(server.serve(pipe));
    let (c_rd, c_wr) = split(client_io);
    let client = ClientBuilder::new("abandoner", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(LineTransport::new(
            BufReader::new(c_rd),
            c_wr,
            SerdeJsonCodec,
        ))
        .await
        .expect("handshake");
    let mut options = turbomcp::client::CallOptions::new();
    if let Some(after) = give_up {
        options = options.with_timeout(after);
    }
    for _ in 0..6 {
        let _ = client
            .call_tool("grind")
            .arguments(Map::new())
            .options(&options)
            .await;
    }
    for _ in 0..100 {
        if gauge.running.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gauge.most.load(Ordering::SeqCst)
}

const LIMIT: usize = 2;

/// A call its client gave up on, or that the server's `call_timeout`
/// answered, still counts against the connection's `max_in_flight` until
/// its handler ends, over a stream as over HTTP: otherwise a client could
/// start slow calls that end early, and run more at once than the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_ended_early_keeps_its_place_under_the_streams_limit() {
    for (how, call_timeout, give_up) in [
        ("given up on", None, Some(Duration::from_millis(100))),
        (
            "answered by call_timeout",
            Some(Duration::from_millis(150)),
            None,
        ),
    ] {
        let most = most_at_once(call_timeout, give_up).await;
        assert!(most >= 1, "{how}: no call ever ran");
        assert!(
            most <= LIMIT,
            "{how}: {most} calls ran at once, past the limit of {LIMIT}"
        );
    }
}
