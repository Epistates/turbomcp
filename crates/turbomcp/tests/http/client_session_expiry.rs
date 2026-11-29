//! An expired legacy session must be re-established, not surfaced as a failure.
//!
//! "When a client receives HTTP 404 in response to a request containing an
//! `Mcp-Session-Id`, it MUST start a new session by sending a new
//! `InitializeRequest` without a session ID attached" (`2025-11-25` and
//! `2025-06-18` §Session Management).
//!
//! Before this the client had no 404 branch at all: the failure reached the
//! caller and the dead session id was replayed on every subsequent POST
//! forever, against a server that answers 404 to exactly that.

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use turbomcp::client::{ClientBuilder, ConnectMode, HttpClientTransport};

/// Mints a session, then declares the *first* one expired the next time it is
/// used — the shape of a server restart or an idle eviction.
#[derive(Default)]
struct Mock {
    minted: Mutex<Vec<String>>,
    /// Session ids the server no longer knows.
    expired: Mutex<Vec<String>>,
    handshakes: AtomicUsize,
    tools_calls: AtomicUsize,
}

async fn handle_post(
    State(s): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(msg): Json<Value>,
) -> Response {
    let method = msg["method"].as_str().unwrap_or_default();
    let sent = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if method == "initialize" {
        let n = s.handshakes.fetch_add(1, Ordering::SeqCst);
        let sid = format!("session-{n}");
        s.minted.lock().unwrap().push(sid.clone());
        // The first session is dead from the moment the second is requested.
        if n > 0 {
            s.expired.lock().unwrap().push("session-0".to_owned());
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock", "version": "1.0" }
            }
        });
        return ([("mcp-session-id", sid)], Json(body)).into_response();
    }

    // Any session-bearing request naming a session the server has forgotten is
    // a 404, which is the whole point of the exercise.
    if let Some(sid) = &sent
        && s.expired.lock().unwrap().contains(sid)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The first `tools/list` after the handshake is answered against a session
    // the server then forgets.
    if method == "tools/list" {
        let n = s.tools_calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            // Forget the session this very request rode in on, so the *next*
            // one 404s.
            if let Some(sid) = sent {
                s.expired.lock().unwrap().push(sid);
            }
        }
        let body = json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": { "tools": [{ "name": "noop", "inputSchema": { "type": "object" } }] }
        });
        return Json(body).into_response();
    }
    StatusCode::ACCEPTED.into_response()
}

async fn serve(mock: Arc<Mock>) -> String {
    let app = Router::new()
        .route("/mcp", post(handle_post))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/mcp")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_session_is_re_established_rather_than_failing_the_call() {
    let mock = Arc::new(Mock::default());
    let url = serve(Arc::clone(&mock)).await;

    let transport = HttpClientTransport::new(&url).expect("transport");
    let client = ClientBuilder::new("expiring", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(transport)
        .await
        .expect("handshake");

    // Succeeds on the original session, which the server then forgets.
    client.list_tools(None).await.expect("first call");

    // This one meets the 404. The client must re-handshake and retry rather
    // than handing the caller an error.
    let tools = client
        .list_tools(None)
        .await
        .expect("an expired session must be re-established, not surfaced");
    assert_eq!(tools.tools.len(), 1);

    assert_eq!(
        mock.handshakes.load(Ordering::SeqCst),
        2,
        "the recovery must be a real second `initialize`"
    );
    let minted = mock.minted.lock().unwrap().clone();
    assert_eq!(minted, ["session-0", "session-1"]);
}

/// A server whose first session asks the client a question on its `GET`
/// stream, then is forgotten (a restart) while the question is open; its
/// second session sends a `ping` under the same id, which a new session may
/// reuse ("MUST NOT have been previously used by the requestor within the
/// same session").
#[derive(Default)]
struct Restarting {
    handshakes: AtomicUsize,
    /// Fired when session 0 is forgotten, ending its `GET` stream.
    forgotten: tokio::sync::Notify,
    /// Session 0's `initialized`: a server sends no request before it.
    initialized: Semaphore,
    expired: std::sync::atomic::AtomicBool,
    /// Every response the client POSTed, with the session it named.
    answers: Mutex<Vec<(String, Value)>>,
}

/// Starts with no permits.
struct Semaphore(tokio::sync::Semaphore);

impl Default for Semaphore {
    fn default() -> Self {
        Self(tokio::sync::Semaphore::new(0))
    }
}

async fn restarting_post(
    State(s): State<Arc<Restarting>>,
    headers: HeaderMap,
    Json(msg): Json<Value>,
) -> Response {
    let sent = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if msg["method"] == "initialize" {
        let n = s.handshakes.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "jsonrpc": "2.0", "id": msg["id"],
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "restarting", "version": "1.0" }
            }
        });
        return ([("mcp-session-id", format!("session-{n}"))], Json(body)).into_response();
    }
    if sent == "session-0" && s.expired.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if msg.get("method").is_none() {
        s.answers.lock().unwrap().push((sent, msg));
        return StatusCode::ACCEPTED.into_response();
    }
    if msg["method"] == "notifications/initialized" && sent == "session-0" {
        s.initialized.0.add_permits(1);
    }
    if msg["method"] == "tools/list" {
        if sent == "session-0" {
            // The restart: session 0 is gone, and its stream with it.
            s.expired.store(true, Ordering::SeqCst);
            s.forgotten.notify_waiters();
            return StatusCode::NOT_FOUND.into_response();
        }
        let body = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": { "tools": [] } });
        return Json(body).into_response();
    }
    StatusCode::ACCEPTED.into_response()
}

async fn restarting_get(State(s): State<Arc<Restarting>>, headers: HeaderMap) -> Response {
    use axum::response::sse::{Event, Sse};
    let sent = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if sent == "session-0" && s.expired.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let request = if sent == "session-0" {
        json!({
            "jsonrpc": "2.0", "id": 0, "method": "elicitation/create",
            "params": {
                "message": "still there?",
                "requestedSchema": { "type": "object", "properties": {} }
            }
        })
    } else {
        json!({ "jsonrpc": "2.0", "id": 0, "method": "ping" })
    };
    let ready = (sent == "session-0").then(|| Arc::clone(&s));
    let first = futures::stream::once(async move {
        if let Some(s) = ready {
            let _ = s.initialized.0.acquire().await;
        }
        Ok::<_, std::convert::Infallible>(Event::default().data(request.to_string()))
    });
    let rest: futures::stream::BoxStream<'static, Result<Event, std::convert::Infallible>> =
        if sent == "session-0" {
            let s = Arc::clone(&s);
            Box::pin(futures::stream::once(async move {
                s.forgotten.notified().await;
                Ok(Event::default().comment("gone"))
            }))
        } else {
            Box::pin(futures::stream::pending())
        };
    Sse::new(futures::StreamExt::chain(first, rest)).into_response()
}

/// Waits on its question until stopped, and says whether it was.
struct Waiting {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    asked: Arc<tokio::sync::Notify>,
}

/// Sets its flag when dropped: the handler was stopped, cancelled or aborted.
struct Stopped(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[turbomcp::client::async_trait]
impl turbomcp::client::ElicitationHandler for Waiting {
    async fn elicit(
        &self,
        ctx: &turbomcp::client::HandlerContext,
        _request: turbomcp::neutral::ElicitParams,
    ) -> turbomcp::client::ClientResult<turbomcp::neutral::ElicitOutcome> {
        let _stopped = Stopped(Arc::clone(&self.cancelled));
        self.asked.notify_one();
        ctx.cancellation.cancelled().await;
        Ok(turbomcp::neutral::ElicitOutcome::new(
            turbomcp::neutral::ElicitAction::Decline,
            serde_json::Map::new(),
        ))
    }
}

/// When its session is replaced, the client gives up the requests the dead
/// session asked of it: their handlers are cancelled, and an answer never
/// reaches the new session, where the same id may name another request. It
/// used to keep them, so the new session's `ping` with a reused id went
/// unanswered as a duplicate, and the old question's answer, re-sent into
/// the new session, would have answered the `ping`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_session_takes_its_questions_with_it() {
    let mock = Arc::new(Restarting::default());
    let app = Router::new()
        .route("/mcp", post(restarting_post).get(restarting_get))
        .with_state(Arc::clone(&mock));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked = Arc::new(tokio::sync::Notify::new());
    let client = ClientBuilder::new("restarting", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_elicitation(Waiting {
            cancelled: Arc::clone(&cancelled),
            asked: Arc::clone(&asked),
        })
        .connect(HttpClientTransport::new(&url).expect("transport"))
        .await
        .expect("handshake");
    tokio::time::timeout(std::time::Duration::from_secs(5), asked.notified())
        .await
        .expect("the first session asks");

    // Meets the restart, recovers, and is answered on the new session.
    client.list_tools(None).await.expect("recovered");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let answered = mock
            .answers
            .lock()
            .unwrap()
            .iter()
            .any(|(session, msg)| session == "session-1" && msg["id"] == 0);
        if answered {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the new session's ping went unanswered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        cancelled.load(Ordering::SeqCst),
        "the dead session's question is cancelled"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let answers = mock.answers.lock().unwrap().clone();
    let to_new: Vec<&Value> = answers
        .iter()
        .filter(|(session, msg)| session == "session-1" && msg["id"] == 0)
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(to_new.len(), 1, "id 0 answered once there: {answers:?}");
    assert_eq!(
        to_new[0]["result"],
        json!({}),
        "and as the ping: {answers:?}"
    );
}
