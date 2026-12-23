//! The HTTP client against servers that do not behave like TurboMCP's own.
//!
//! Every case here passed CI before its fix, because the existing tests talk to
//! a server that never sends a plain-text 400, never expires a session under an
//! idle client, and never lets a response stream drop.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};
use turbomcp::client::{ClientBuilder, ConnectMode, HttpClientLimits, HttpClientTransport};

/// One request as the server saw it.
#[derive(Clone, Debug)]
struct Seen {
    rpc: String,
    session: Option<String>,
    version: Option<String>,
    auth: Option<String>,
}

type Script = dyn Fn(&Mock, &str, &Value, Option<&str>) -> Response + Send + Sync;

struct Mock {
    seen: Mutex<Vec<Seen>>,
    handshakes: AtomicUsize,
    expired: Mutex<Vec<String>>,
    script: Box<Script>,
}

impl Mock {
    fn new(
        script: impl Fn(&Mock, &str, &Value, Option<&str>) -> Response + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            handshakes: AtomicUsize::new(0),
            expired: Mutex::new(Vec::new()),
            script: Box::new(script),
        })
    }

    fn seen(&self, rpc: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.rpc == rpc)
            .cloned()
            .collect()
    }

    fn record(&self, rpc: &str, headers: &HeaderMap) -> Option<String> {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let session = get("mcp-session-id");
        self.seen.lock().unwrap().push(Seen {
            rpc: rpc.to_owned(),
            session: session.clone(),
            version: get("mcp-protocol-version"),
            auth: get("authorization"),
        });
        session
    }
}

fn result(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

/// An `initialize` answer minting `session-N`.
fn initialize(mock: &Mock, id: &Value) -> Response {
    let n = mock.handshakes.fetch_add(1, Ordering::SeqCst);
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": {
        "protocolVersion": "2025-11-25",
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "mock", "version": "1.0" }
    }});
    ([("mcp-session-id", format!("session-{n}"))], Json(body)).into_response()
}

/// An SSE stream that sends `first`, then breaks at the transport, as a
/// connection a proxy or a restarting server drops does.
fn broken_stream(first: &'static str) -> Response {
    // The break comes a moment after the first event, so the headers and that
    // event are on the wire first.
    let body = Body::from_stream(futures::StreamExt::chain(
        futures::stream::once(async move { Ok::<_, std::io::Error>(first.to_owned()) }),
        futures::stream::once(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err(std::io::Error::other("the connection dropped"))
        }),
    ));
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

/// A stream that stays open, sending nothing.
fn idle_stream() -> Response {
    let body = Body::from_stream(futures::stream::pending::<Result<String, Infallible>>());
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn serve(mock: Arc<Mock>) -> String {
    async fn on_post(
        State(mock): State<Arc<Mock>>,
        headers: HeaderMap,
        Json(msg): Json<Value>,
    ) -> Response {
        let rpc = msg["method"].as_str().unwrap_or("<response>").to_owned();
        let session = mock.record(&rpc, &headers);
        (mock.script)(&mock, &rpc, &msg, session.as_deref())
    }
    async fn on_get(State(mock): State<Arc<Mock>>, headers: HeaderMap) -> Response {
        // A GET naming the last event it saw resumes a request's stream; any
        // other is the standalone stream.
        let rpc = if headers.contains_key("last-event-id") {
            "<resume>"
        } else {
            "<stream>"
        };
        let session = mock.record(rpc, &headers);
        (mock.script)(&mock, rpc, &Value::Null, session.as_deref())
    }
    async fn on_delete(State(mock): State<Arc<Mock>>, headers: HeaderMap) -> Response {
        mock.record("<delete>", &headers);
        StatusCode::NO_CONTENT.into_response()
    }
    let app = Router::new()
        .route("/mcp", post(on_post).get(on_get).delete(on_delete))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/mcp")
}

/// The standalone stream is always open, so it is usually the first thing to
/// meet an expired session. Its 404 used to clear the session id instead of
/// recovering: every later POST went out sessionless, got a 400 rather than the
/// 404 that triggers recovery, and the client stayed broken for good. The
/// recovery must also send `notifications/initialized` on the new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_the_stream_finds_expired_is_re_established() {
    let mock = Mock::new(|mock, rpc, msg, session| {
        if let Some(sid) = session
            && mock.expired.lock().unwrap().iter().any(|e| e == sid)
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        match rpc {
            "initialize" => initialize(mock, &msg["id"]),
            // The first stream finds its session already forgotten.
            "<stream>" if session == Some("session-0") => {
                mock.expired.lock().unwrap().push("session-0".into());
                StatusCode::NOT_FOUND.into_response()
            }
            "<stream>" => idle_stream(),
            "tools/list" => result(&msg["id"], json!({ "tools": [] })),
            _ => StatusCode::ACCEPTED.into_response(),
        }
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("idle", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");

    // Give the stream time to meet the 404 and recover.
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .list_tools()
        .await
        .expect("the client recovered the session the stream found expired");

    assert_eq!(
        mock.handshakes.load(Ordering::SeqCst),
        2,
        "one recovery handshake"
    );
    let lists = mock.seen("tools/list");
    assert_eq!(lists.last().unwrap().session.as_deref(), Some("session-1"));
    let initialized = mock.seen("notifications/initialized");
    assert!(
        initialized
            .iter()
            .any(|s| s.session.as_deref() == Some("session-1")),
        "the new session is confirmed with `initialized`: {initialized:?}"
    );
}

/// go-sdk answers an unrecognized `MCP-Protocol-Version` with a plain-text
/// 400. That is a legacy server; the probe used to give up on it. And the
/// fallback `initialize` used to carry the probe's `2026-07-28` header, which
/// the same server refuses again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_falls_back_past_a_plain_text_400_without_the_probe_version() {
    let mock = Mock::new(|mock, rpc, msg, _| match rpc {
        "server/discover" => (
            StatusCode::BAD_REQUEST,
            "Bad Request: unsupported protocol version",
        )
            .into_response(),
        "initialize" => initialize(mock, &msg["id"]),
        "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("auto", "1.0.0")
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("a plain-text 400 to the probe means legacy");
    assert_eq!(client.protocol_version().as_str(), "2025-11-25");

    let init = mock.seen("initialize");
    assert_eq!(init.len(), 1);
    assert_eq!(
        init[0].version, None,
        "initialize negotiates; it claims no version"
    );
}

/// "The client MUST include the `MCP-Protocol-Version` header on all
/// subsequent requests" — including the closing `DELETE`, which a strict
/// server otherwise refuses, leaving the session behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_closing_delete_carries_the_protocol_version() {
    let mock = Mock::new(|mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("closer", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .unwrap();
    client.close().await;

    let delete = mock.seen("<delete>");
    assert_eq!(delete.len(), 1);
    assert_eq!(delete[0].version.as_deref(), Some("2025-11-25"));
}

fn discover(id: &Value) -> Response {
    result(
        id,
        json!({
            "resultType": "complete", "ttlMs": 0, "cacheScope": "private",
            "supportedVersions": ["2026-07-28"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "mock", "version": "1.0" }
        }),
    )
}

/// A response stream that ends before the response used to leave the caller
/// waiting out the whole timeout, then report it as a timeout. 2026-07-28:
/// "A broken response stream loses the in-flight request; clients MUST
/// re-issue it as a new request with a new request ID". A list is re-issued; a
/// tool call is reported, since running it again could repeat its effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_response_stream_fails_fast_and_reads_are_re_issued() {
    let lists = Arc::new(AtomicUsize::new(0));
    let mock = {
        let lists = Arc::clone(&lists);
        Mock::new(move |_, rpc, msg, _| match rpc {
            "server/discover" => discover(&msg["id"]),
            // The first `tools/list` stream closes with nothing on it.
            "tools/list" if lists.fetch_add(1, Ordering::SeqCst) == 0 => {
                ([(header::CONTENT_TYPE, "text/event-stream")], "").into_response()
            }
            "tools/list" => result(
                &msg["id"],
                json!({ "resultType": "complete", "ttlMs": 0, "cacheScope": "private", "tools": [] }),
            ),
            "tools/call" => ([(header::CONTENT_TYPE, "text/event-stream")], "").into_response(),
            _ => StatusCode::ACCEPTED.into_response(),
        })
    };
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("lossy", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_timeout(Duration::from_secs(20))
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .unwrap();

    client.list_tools().await.expect("re-issued once");
    assert_eq!(
        lists.load(Ordering::SeqCst),
        2,
        "the lost request and its re-issue"
    );

    let started = Instant::now();
    let err = client
        .call_tool("t")
        .arguments(Map::new())
        .await
        .expect_err("a tool call is not re-run");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "failed fast: {:?}",
        started.elapsed()
    );
    assert!(err.to_string().contains("stream"), "{err}");
    assert_eq!(mock.seen("tools/call").len(), 1);
}

/// Running out of POST slots used to be treated as the transport failing, which
/// ended the client and every call in flight. Only the call that did not fit
/// fails now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_out_of_post_slots_fails_one_call_not_the_client() {
    let mock = Mock::new(|_, rpc, msg, _| match rpc {
        "server/discover" => discover(&msg["id"]),
        "tools/call" => {
            // Hold the slot long enough for the second call to arrive: the
            // body arrives late, and the client holds the POST until it does.
            let body = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {
                "resultType": "complete", "content": [], "isError": false
            }})
            .to_string();
            let late = futures::stream::once(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok::<_, Infallible>(body)
            });
            (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from_stream(late),
            )
                .into_response()
        }
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let mut limits = HttpClientLimits::default();
    limits.max_posts = 1;
    let transport = HttpClientTransport::new(&url).unwrap().with_limits(limits);
    let client = ClientBuilder::new("tight", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(transport)
        .await
        .unwrap();

    let (first, second) = tokio::join!(client.call_tool("a").arguments(Map::new()), async {
        // Wait until the first call holds the slot. A fixed head start lost
        // the race on a loaded CI runner, and then the *first* call was the
        // one refused. Bounded, so a first call that never reaches the
        // server fails the test instead of hanging it.
        tokio::time::timeout(Duration::from_secs(10), async {
            while mock.seen("tools/call").is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first call reached the server");
        client.call_tool("b").arguments(Map::new()).await
    });
    assert!(first.is_ok(), "{first:?}");
    let refused = second.expect_err("no slot for the second call");
    assert!(refused.to_string().contains("max_posts"), "{refused}");

    client
        .call_tool("c")
        .arguments(Map::new())
        .await
        .expect("the client is still connected");
}

/// A slot is free again by the time its caller has the response: with one
/// slot, back-to-back calls never collide with the call before them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_calls_never_find_their_own_slot_taken() {
    let mock = Mock::new(|_, rpc, msg, _| match rpc {
        "server/discover" => discover(&msg["id"]),
        "tools/call" => result(
            &msg["id"],
            json!({ "resultType": "complete", "content": [], "isError": false }),
        ),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let mut limits = HttpClientLimits::default();
    limits.max_posts = 1;
    let client = ClientBuilder::new("sequential", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(HttpClientTransport::new(&url).unwrap().with_limits(limits))
        .await
        .unwrap();
    for n in 0..300 {
        client
            .call_tool("t")
            .arguments(Map::new())
            .await
            .unwrap_or_else(|e| panic!("call {n} was refused: {e}"));
    }
}

/// Concurrent calls meeting an expired session all recover. Recovery cleared
/// the session id before re-initializing, so a call that started during the
/// re-handshake went out with no session at all, got the server's `400`
/// "session required", and failed for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_racing_a_session_recovery_never_go_out_sessionless() {
    let recovering = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&recovering);
    let mock = Mock::new(move |mock, rpc, msg, session| {
        if let Some(sid) = session
            && mock.expired.lock().unwrap().iter().any(|e| e == sid)
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        match rpc {
            "initialize" => {
                // A slow re-handshake: the window the other calls race.
                if mock.handshakes.load(Ordering::SeqCst) > 0 {
                    flag.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                }
                initialize(mock, &msg["id"])
            }
            "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            "tools/list" if session.is_none() => {
                (StatusCode::BAD_REQUEST, "session required").into_response()
            }
            "tools/list" => result(&msg["id"], json!({ "tools": [] })),
            _ => StatusCode::ACCEPTED.into_response(),
        }
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("racer", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");

    mock.expired.lock().unwrap().push("session-0".into());
    let first = tokio::spawn({
        let client = client.clone();
        async move { client.list_tools().await }
    });
    // The rest start once the recovery handshake is under way.
    while !recovering.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let racing = (0..3).map(|_| {
        let client = client.clone();
        async move { client.list_tools().await }
    });
    for outcome in futures::future::join_all(racing).await {
        outcome.expect("a call racing the recovery recovers too");
    }
    first
        .await
        .unwrap()
        .expect("the call that found it expired recovers");
    assert!(
        mock.seen("tools/list").iter().all(|s| s.session.is_some()),
        "no call went out sessionless: {:?}",
        mock.seen("tools/list")
    );
    assert_eq!(mock.handshakes.load(Ordering::SeqCst), 2, "one recovery");
}

/// A JSON answer that isn't the request's response fails the request at
/// once; an id-less error answers it. Both used to leave the caller waiting
/// for an answer that POST would never carry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_json_answer_that_is_not_the_response_fails_the_call() {
    let mock = Mock::new(|mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        "tools/list" => result(&json!("someone-else"), json!({ "tools": [] })),
        "tools/call" => Json(json!({
            "jsonrpc": "2.0",
            "error": { "code": -32600, "message": "unreadable" },
        }))
        .into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("strict", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");

    let wrong = tokio::time::timeout(Duration::from_secs(5), client.list_tools())
        .await
        .expect("answered, not left waiting");
    assert!(wrong.is_err());
    let idless = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_tool("t").arguments(Map::new()),
    )
    .await
    .expect("answered, not left waiting");
    let err = idless.expect_err("the id-less error is this request's");
    assert_eq!(err.as_rpc().map(|e| e.code), Some(-32600), "{err:?}");
}

/// A standalone stream answered `200` with no event stream is backed off
/// like a refusal; it was re-requested at the server's `retry` forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_200_that_is_not_a_stream_is_backed_off() {
    let mock = Mock::new(|mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        "<stream>" => Json(json!({})).into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let _client = ClientBuilder::new("patient", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let gets = mock.seen("<stream>").len();
    assert!(
        gets <= 2,
        "backed off (1s, then 2s, …): {gets} GETs in 2.5s"
    );
}

/// An `initialize` answer at `version`, minting `session-N`, that offers
/// resource subscriptions and logging.
fn initialize_offering(mock: &Mock, id: &Value, version: &str) -> Response {
    let n = mock.handshakes.fetch_add(1, Ordering::SeqCst);
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": {
        "protocolVersion": version,
        "capabilities": { "resources": { "subscribe": true }, "logging": {}, "tools": {} },
        "serverInfo": { "name": "mock", "version": "1.0" }
    }});
    ([("mcp-session-id", format!("session-{n}"))], Json(body)).into_response()
}

/// A recovered session gets its subscriptions and log level back: the server
/// forgot them with the old session, and `resources/updated` and log
/// messages stopped without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovered_session_gets_its_subscriptions_and_log_level_back() {
    let mock = Mock::new(|mock, rpc, msg, session| {
        if let Some(sid) = session
            && mock.expired.lock().unwrap().iter().any(|e| e == sid)
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        match rpc {
            "initialize" => initialize_offering(mock, &msg["id"], "2025-11-25"),
            "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            "tools/list" => result(&msg["id"], json!({ "tools": [] })),
            "resources/subscribe" | "logging/setLevel" => result(&msg["id"], json!({})),
            _ => StatusCode::ACCEPTED.into_response(),
        }
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("keeper", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");
    client.subscribe_resource("mem://watched").await.unwrap();
    client.set_level(turbomcp::LogLevel::Warning).await.unwrap();

    mock.expired.lock().unwrap().push("session-0".into());
    client.list_tools().await.expect("recovered");

    let on_new = |rpc: &str| {
        mock.seen(rpc)
            .iter()
            .any(|s| s.session.as_deref() == Some("session-1"))
    };
    assert!(on_new("resources/subscribe"), "the subscription is renewed");
    assert!(on_new("logging/setLevel"), "the log level is set again");
}

/// A replacement session that negotiates another revision is refused: the
/// client was told the first answer and speaks its shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_session_on_another_revision_is_refused() {
    let mock = Mock::new(|mock, rpc, msg, session| {
        if let Some(sid) = session
            && mock.expired.lock().unwrap().iter().any(|e| e == sid)
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        match rpc {
            "initialize" if mock.handshakes.load(Ordering::SeqCst) == 0 => {
                initialize_offering(mock, &msg["id"], "2025-11-25")
            }
            "initialize" => initialize_offering(mock, &msg["id"], "2025-06-18"),
            "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            "tools/list" => result(&msg["id"], json!({ "tools": [] })),
            _ => StatusCode::ACCEPTED.into_response(),
        }
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("strict", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");
    mock.expired.lock().unwrap().push("session-0".into());
    let err = client.list_tools().await.expect_err("refused");
    assert!(err.to_string().contains("negotiated 2025-06-18"), "{err}");
}

/// Swaps its token once the server challenges the old one.
struct Rotating {
    token: Mutex<String>,
}

#[turbomcp::client::async_trait]
impl turbomcp::client::BearerSource for Rotating {
    async fn bearer(&self) -> Option<turbomcp::client::Zeroizing<String>> {
        Some(turbomcp::client::Zeroizing::new(
            self.token.lock().unwrap().clone(),
        ))
    }

    async fn on_challenge(
        &self,
        status: u16,
        _header: Option<&str>,
        _rejected: Option<&str>,
    ) -> Result<bool, String> {
        if status == 401 {
            *self.token.lock().unwrap() = "fresh".into();
            return Ok(true);
        }
        Ok(false)
    }
}

/// The standalone stream answers a `401` through the bearer source, as a
/// POST does: it used to retry the refused token forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_standalone_stream_answers_an_auth_challenge() {
    let mock = Mock::new(|mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        "<stream>" => {
            let fresh = mock
                .seen("<stream>")
                .last()
                .is_some_and(|s| s.auth.as_deref() == Some("Bearer fresh"));
            if fresh {
                idle_stream()
            } else {
                StatusCode::UNAUTHORIZED.into_response()
            }
        }
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let source = Arc::new(Rotating {
        token: Mutex::new("stale".into()),
    });
    let _client = ClientBuilder::new("rotating", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(
            HttpClientTransport::new(&url)
                .unwrap()
                .with_bearer_source(source),
        )
        .await
        .expect("handshake");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let gets = mock.seen("<stream>");
    assert!(
        gets.iter()
            .any(|s| s.auth.as_deref() == Some("Bearer fresh")),
        "the stream came back with the refreshed token: {gets:?}"
    );
}

/// 2026-07-28: "A broken response stream loses the in-flight request; clients
/// MUST re-issue it as a new request with a new request ID". A stream that
/// broke at the transport, rather than ending cleanly, was reported as an
/// error the server never sent, and a read was never re-issued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_response_stream_broken_at_the_transport_is_lost_and_a_read_re_issued() {
    let lists = Arc::new(AtomicUsize::new(0));
    let mock = {
        let lists = Arc::clone(&lists);
        Mock::new(move |_, rpc, msg, _| match rpc {
            "server/discover" => discover(&msg["id"]),
            "tools/list" if lists.fetch_add(1, Ordering::SeqCst) == 0 => {
                broken_stream(": working on it\n\n")
            }
            "tools/list" => result(
                &msg["id"],
                json!({ "resultType": "complete", "ttlMs": 0, "cacheScope": "private", "tools": [] }),
            ),
            _ => StatusCode::ACCEPTED.into_response(),
        })
    };
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("lossy", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_timeout(Duration::from_secs(20))
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .unwrap();

    client
        .list_tools()
        .await
        .expect("the read is re-issued after its stream broke");
    assert_eq!(
        lists.load(Ordering::SeqCst),
        2,
        "the lost request and its re-issue"
    );
}

/// A resumable stream that drops is resumed with `Last-Event-ID`, and a
/// resume the server can't take yet (it is restarting, or a proxy in front
/// answers 503) is tried again with backoff, up to the limit, rather than
/// failing the call on the first try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_refused_for_a_while_is_tried_again() {
    let asked = Arc::new(Mutex::new(Value::Null));
    let mock = Mock::new(move |mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        "tools/list" => {
            *asked.lock().unwrap() = msg["id"].clone();
            broken_stream("id: s-1\nretry: 100\ndata: \n\n")
        }
        "<resume>" if mock.seen("<resume>").len() <= 2 => {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        "<resume>" => {
            let id = asked.lock().unwrap().clone();
            let frame = json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } });
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("id: s-2\ndata: {frame}\n\n"),
            )
                .into_response()
        }
        "<stream>" => idle_stream(),
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("resumer", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_timeout(Duration::from_secs(20))
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .unwrap();

    let tools = client
        .list_tools()
        .await
        .expect("resumed after two refusals");
    assert!(tools.tools.is_empty());
    let resumes = mock.seen("<resume>");
    assert_eq!(resumes.len(), 3, "two refused, then served");
}

/// An event larger than the client accepts fails the standalone stream, and
/// the client reconnects. Resuming from the last event it saw meant the server
/// replayed the same event every time, failing it again, so everything the
/// server sent after it (its requests, its notifications) never arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_event_does_not_wedge_the_standalone_stream() {
    // A small event sets the client's cursor; the next is too large. A resume
    // from that cursor replays the large one.
    let small = json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": {
        "level": "info", "data": "hello"
    }});
    let big = format!(
        "id: e-1\ndata: {}\n\n",
        json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": {
            "level": "info", "data": "x".repeat(4096)
        }})
    );
    let mock = Mock::new(move |mock, rpc, msg, _| match rpc {
        "initialize" => initialize(mock, &msg["id"]),
        // The first stream, and any resume from after it, carries the event
        // that's too large.
        "<stream>" if mock.seen("<stream>").len() == 1 => {
            // Two writes, as a live stream sends them.
            let first = format!("id: e-0\ndata: {small}\n\n");
            let then = big.clone();
            let body = Body::from_stream(futures::StreamExt::chain(
                futures::stream::once(async move { Ok::<_, Infallible>(first) }),
                futures::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(then)
                }),
            ));
            ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
        }
        "<resume>" => ([(header::CONTENT_TYPE, "text/event-stream")], big.clone()).into_response(),
        // A fresh stream carries a request the client has to answer.
        "<stream>" => {
            let ping = json!({ "jsonrpc": "2.0", "id": "srv-1", "method": "ping" });
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("id: e-2\ndata: {ping}\n\n"),
            )
                .into_response()
        }
        _ => StatusCode::ACCEPTED.into_response(),
    });
    let url = serve(Arc::clone(&mock)).await;
    let mut limits = HttpClientLimits::default();
    limits.max_response_bytes = 1024;
    let _client = ClientBuilder::new("small", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_timeout(Duration::from_secs(20))
        .connect(HttpClientTransport::new(&url).unwrap().with_limits(limits))
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while mock.seen("<response>").is_empty() {
        assert!(
            Instant::now() < deadline,
            "the server's request never arrived: {} resumes replayed the oversized event",
            mock.seen("<resume>").len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Session recovery restores the session's subscriptions on the call that
/// found it expired. When that call was given up on (its timeout, a
/// notification's cap) partway through a long replay, the rest of the replay
/// went with it, and since the new session was in place by then, recovery
/// never ran again: those subscriptions were gone for the life of the
/// connection. The replay now finishes whatever happens to the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_outlives_the_call_that_started_it() {
    const WATCHED: usize = 20;
    let mock = Mock::new(|mock, rpc, msg, session| {
        if let Some(sid) = session
            && mock.expired.lock().unwrap().iter().any(|e| e == sid)
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        match rpc {
            "initialize" => initialize_offering(mock, &msg["id"], "2025-11-25"),
            "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            "tools/list" => result(&msg["id"], json!({ "tools": [] })),
            // On the new session, each renewal takes a while.
            "resources/subscribe" if session == Some("session-1") => {
                let frame = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }).to_string();
                let body = Body::from_stream(futures::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok::<_, Infallible>(frame)
                }));
                ([(header::CONTENT_TYPE, "application/json")], body).into_response()
            }
            "resources/subscribe" => result(&msg["id"], json!({})),
            _ => StatusCode::ACCEPTED.into_response(),
        }
    });
    let url = serve(Arc::clone(&mock)).await;
    let client = ClientBuilder::new("keeper", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(HttpClientTransport::new(&url).unwrap())
        .await
        .expect("handshake");
    for n in 0..WATCHED {
        client
            .subscribe_resource(format!("mem://watched/{n}"))
            .await
            .unwrap();
    }

    mock.expired.lock().unwrap().push("session-0".into());
    // The replay takes about a second; this call gives up long before.
    let impatient = turbomcp::client::CallOptions::new().with_timeout(Duration::from_millis(200));
    let _ = client
        .call_tool("anything")
        .arguments(Map::new())
        .options(&impatient)
        .await;

    let renewed = || {
        mock.seen("resources/subscribe")
            .iter()
            .filter(|s| s.session.as_deref() == Some("session-1"))
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while renewed() < WATCHED {
        assert!(
            Instant::now() < deadline,
            "only {} of {WATCHED} subscriptions were renewed",
            renewed()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Feed exactly the same bytes through stdio, JSON POST and SSE POST.
/// A rejected line has no associated request. A rejected POST has precisely
/// one caller to fail, even if none of the members carried an id.
#[tokio::test]
async fn batches_are_negotiated_and_members_are_recoverable_on_both_transports() {
    use turbomcp::{Extensions, JsonRpcMessage, JsonRpcRequest, ProtocolVersion, Transport};
    use turbomcp_service::{WireVersion, io::LineTransport};

    const MIXED: &str = r#"[{"jsonrpc":"2.0","method":"notifications/x"},7,{"jsonrpc":"2.0","id":"broken","method":42},{"jsonrpc":"2.0","id":7,"result":{}}]"#;

    async fn check<T: Transport>(
        mut transport: T,
        version: Option<ProtocolVersion>,
        body: &str,
        post: bool,
    ) {
        let accepted = version == Some(ProtocolVersion::V2025_03_26) && body == MIXED;
        if let Some(version) = version {
            transport
                .send_with(
                    turbomcp::JsonRpcNotification::new("notifications/initialized", None).into(),
                    Extensions::new().with(WireVersion(version)),
                )
                .await
                .unwrap();
        }
        transport
            .send(JsonRpcRequest::new(7, "ping", None).into())
            .await
            .unwrap();
        if accepted {
            assert!(matches!(
                transport.recv().await.unwrap(),
                Some(JsonRpcMessage::Notification(_))
            ));
            for id in [None, Some("broken".into())] {
                let error = T::invalid_frame(transport.recv().await.unwrap_err()).unwrap();
                assert_eq!(error.id, id);
                assert!(!error.is_response);
            }
        }
        if post || accepted {
            let Some(JsonRpcMessage::Response(answer)) = transport.recv().await.unwrap() else {
                panic!("expected POST outcome or final batch member");
            };
            assert_eq!(answer.id, Some(7.into()));
            assert_eq!(answer.is_error(), !accepted);
        } else {
            let error = T::invalid_frame(transport.recv().await.unwrap_err()).unwrap();
            assert_eq!(error.id, None);
            assert!(transport.recv().await.unwrap().is_none());
        }
        transport.close().await.unwrap();
    }

    tokio::time::timeout(Duration::from_secs(15), async {
        for body in [MIXED, "[]", "[1,]", "\x0c[1]", "[1]\x0c"] {
            let mock = Mock::new(move |_, rpc, _, _| match rpc {
                "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                _ => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
            });
            let json_url = serve(mock).await;
            let mock = Mock::new(move |_, rpc, _, _| match rpc {
                "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                "<stream>" => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                _ => (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {body}\n\n"),
                )
                    .into_response(),
            });
            let sse_url = serve(mock).await;
            for version in [
                None,
                Some(ProtocolVersion::V2025_03_26),
                Some(ProtocolVersion::V2025_11_25),
            ] {
                let line = LineTransport::new(body.as_bytes(), Vec::new(), turbomcp::DefaultCodec)
                    .with_batches();
                check(line, version.clone(), body, false).await;
                for url in [&json_url, &sse_url] {
                    check(
                        HttpClientTransport::new(url).unwrap(),
                        version.clone(),
                        body,
                        true,
                    )
                    .await;
                }
            }
        }
    })
    .await
    .expect("batch handling left a request waiting");
}

#[tokio::test]
async fn standalone_batch_responses_cannot_answer_a_post() {
    use turbomcp::{Extensions, JsonRpcMessage, JsonRpcRequest, ProtocolVersion, Transport};
    use turbomcp_service::WireVersion;
    let mock = Mock::new(|_, rpc, _, _| {
        match rpc {
        "<stream>" => (
            [(header::CONTENT_TYPE, "text/event-stream")],
            concat!(
                "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n",
                "data: [{\"jsonrpc\":\"2.0\",\"id\":7,\"error\":false},",
                "{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}},",
                "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32600,\"message\":\"bad\"}},",
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/x\"}]\n\n"
            )
        ).into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        _ => idle_stream(),
    }
    });
    let mut transport = HttpClientTransport::new(serve(mock).await).unwrap();
    transport
        .send_with(
            turbomcp::JsonRpcNotification::new("notifications/initialized", None).into(),
            Extensions::new().with(WireVersion(ProtocolVersion::V2025_03_26)),
        )
        .await
        .unwrap();
    transport
        .send(JsonRpcRequest::new(7, "ping", None).into())
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), transport.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(received, Some(JsonRpcMessage::Notification(_))));
    transport.close().await.unwrap();
}

#[tokio::test]
async fn a_broken_batch_response_fails_the_matching_call_only() {
    use turbomcp::client::ClientError;
    for sse in [false, true] {
        let mock = Mock::new(move |_, rpc, msg, _| {
            let id = &msg["id"];
            let batch = match rpc {
                "initialize" => {
                    return result(
                        id,
                        json!({
                            "protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
                            "serverInfo": {"name":"legacy","version":"1"}
                        }),
                    );
                }
                "<stream>" => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
                "tools/list" => json!([
                    {"jsonrpc":"2.0","id":id,"error":false},
                    {"jsonrpc":"2.0","id":id,"result":{"tools":[]}}
                ]),
                "tools/call" => json!([
                    {"jsonrpc":"2.0","id":"unrelated","error":false},
                    {"jsonrpc":"2.0","id":id.to_string(),"result":{"content":[{"type":"text","text":"ok"}]}}
                ]),
                _ => return StatusCode::ACCEPTED.into_response(),
            };
            if sse {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {batch}\n\n"),
                )
                    .into_response()
            } else {
                Json(batch).into_response()
            }
        });
        let client = ClientBuilder::new("strict", "1")
            .with_connect_mode(ConnectMode::Stateful)
            .connect(HttpClientTransport::new(serve(mock).await).unwrap())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let (list, call) = tokio::join!(
                client.list_tools(),
                client.call_tool("echo").arguments(json!({}))
            );
            assert!(matches!(list, Err(ClientError::Decode(_))));
            assert_eq!(call.unwrap().text_content().as_deref(), Some("ok"));
        })
        .await
        .expect("a broken batch response must settle its call");
    }
}
