//! The per-request lazy SSE upgrade on `POST`: a request whose handler emits
//! nothing answers plain JSON exactly as before; one that pushes mid-flight
//! messages answers a request-scoped `text/event-stream`; and dropping that
//! stream drops the in-flight call (HTTP's cancellation signal).

#![cfg(feature = "http-server")]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, McpError, McpRequest, McpResult,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_service::{Peer, ProtocolError};
use turbomcp_transport_http::{HttpConfig, service};

fn call_request(id: i64) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {
            "name": "echo",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        }
    });
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        // The draft envelope requires the mirrored request-metadata headers.
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "echo")
        .body(Body::from(body.to_string()))
        .unwrap()
}

// ---- no mid-flight pushes → plain JSON, exactly as before ----------------------

#[derive(Clone)]
struct Quiet;

impl McpServerCore for Quiet {
    fn server_info(&self) -> Implementation {
        Implementation::new("quiet", "0.1.0")
    }
}

impl WithTools for Quiet {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "echo",
            serde_json::json!({"type":"object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("ok"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quiet_request_answers_plain_json() {
    let app = service(
        VersionDispatcher::new(Quiet, MethodRouter::new().with_tools()),
        HttpConfig::new(),
    );
    let resp = app.oneshot(call_request(1)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json"),
        "no mid-flight messages → no SSE upgrade"
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["result"]["content"][0]["text"], "ok");
}

// ---- progress upgrades the POST to a request-scoped stream ---------------------

#[derive(Clone)]
struct Slow;

impl McpServerCore for Slow {
    fn server_info(&self) -> Implementation {
        Implementation::new("slow", "0.1.0")
    }
}

impl WithTools for Slow {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "slow",
            serde_json::json!({"type":"object"}),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        ctx.progress.report(1.0, Some(2.0), Some("halfway")).await;
        ctx.progress.report(2.0, Some(2.0), None).await;
        Ok(neutral::CallToolResult::text("done"))
    }
}

fn call_with_token(id: i64) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {
            "name": "slow",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "progressToken": "tok-9",
            },
        }
    });
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        // The draft envelope requires the mirrored request-metadata headers.
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "slow")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Collect every `data:` event until the stream ends.
async fn all_sse_events(body: turbomcp_transport_http::HttpBody) -> Vec<Value> {
    let bytes = tokio::time::timeout(Duration::from_secs(5), body.collect())
        .await
        .expect("the stream should terminate")
        .unwrap()
        .to_bytes();
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| l.strip_prefix("data: ").or_else(|| l.strip_prefix("data:")))
        .map(|d| serde_json::from_str(d).expect("SSE data is JSON"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_notifications_ride_the_posts_own_stream() {
    let app = service(
        VersionDispatcher::new(Slow, MethodRouter::new().with_tools()),
        HttpConfig::new(),
    );
    let resp = app.oneshot(call_with_token(5)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"),
        "progress upgrades the response to SSE"
    );

    let events = all_sse_events(resp.into_body()).await;
    assert_eq!(events.len(), 3, "two progress events + the final response");
    assert_eq!(events[0]["method"], "notifications/progress");
    assert_eq!(events[0]["params"]["progressToken"], "tok-9");
    assert_eq!(events[0]["params"]["progress"], 1.0);
    assert_eq!(events[1]["params"]["progress"], 2.0);
    assert_eq!(events[2]["id"], 5);
    assert_eq!(events[2]["result"]["content"][0]["text"], "done");
}

// ---- the 2025-11-25 primer event ------------------------------------------------

fn legacy_initialize() -> Request<Body> {
    initialize_at("2025-11-25")
}

fn initialize_at(version: &str) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "primer-test", "version": "0.0.0" },
        }
    });
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn legacy_call_with_token(id: i64, session: &str) -> Request<Body> {
    call_at(id, session, "2025-11-25")
}

fn call_at(id: i64, session: &str, version: &str) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {
            "name": "slow",
            "arguments": {},
            "_meta": { "progressToken": "tok-legacy" },
        }
    });
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-session-id", session)
        .header("MCP-Protocol-Version", version)
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// The streamed body of a progress-reporting call at `version`, on `config`.
async fn streamed_call(config: HttpConfig, version: &str) -> String {
    let app = service(
        VersionDispatcher::new(Slow, MethodRouter::new().with_tools()),
        config,
    );
    let init = app.clone().oneshot(initialize_at(version)).await.unwrap();
    let session = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let resp = app.oneshot(call_at(7, &session, version)).await.unwrap();
    let bytes = tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the stream should terminate")
        .unwrap()
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// By default a session's response streams are resumable (a bounded
/// in-memory event store): every event has an id, and a `2025-11-25` stream
/// opens with the priming event the transport SHOULD send. `2025-06-18`
/// predates priming, so its stream has ids but no empty-`data` primer a
/// strict client might try to parse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_streams_are_resumable_and_primed_on_2025_11_25() {
    let current = streamed_call(HttpConfig::new(), "2025-11-25").await;
    let first = current.lines().take(2).collect::<Vec<_>>();
    assert!(
        first[0].starts_with("id:") && first[1] == "data: ",
        "{current:?}"
    );

    let older = streamed_call(HttpConfig::new(), "2025-06-18").await;
    assert!(older.lines().any(|l| l.starts_with("id:")), "{older:?}");
    assert!(
        !older.lines().any(|l| l == "data: " || l == "data:"),
        "no primer on 2025-06-18: {older:?}"
    );
}

/// Without an event store, a POST-response SSE stream carries no event `id`,
/// because nothing would replay it.
///
/// Attaching one is a MAY under §Resumability and Redelivery, and it is what
/// tells a client it may reconnect with `Last-Event-ID` and be caught up.
/// Nothing here reads that header — and v4's own client sends it — so the
/// primer turned a visible disconnect into a silent gap the client believed it
/// had recovered from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_streams_advertise_no_resumability_they_cannot_honour() {
    let app = service(
        VersionDispatcher::new(Slow, MethodRouter::new().with_tools()),
        HttpConfig::new().without_event_store(),
    );

    let init = app.clone().oneshot(legacy_initialize()).await.unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let session = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    let resp = app
        .oneshot(legacy_call_with_token(7, &session))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"),
        "progress upgrades the response to SSE"
    );

    let bytes = tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the stream should terminate")
        .unwrap()
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);

    assert!(
        !text.lines().any(|l| l.starts_with("id:")),
        "no event id, so no client believes it can resume: {text:?}"
    );

    // The JSON-RPC frames are the whole stream, untouched.
    let frames: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: ").or_else(|| l.strip_prefix("data:")))
        .filter(|d| !d.is_empty())
        .map(|d| serde_json::from_str(d).expect("SSE data is JSON"))
        .collect();
    assert_eq!(frames.len(), 3, "two progress events + the final response");
    assert_eq!(frames[0]["method"], "notifications/progress");
    assert_eq!(frames[2]["id"], 7);
    assert_eq!(frames[2]["result"]["content"][0]["text"], "done");
}

/// The draft dropped SSE resumability ("Resumable SSE streams via
/// `Last-Event-ID` are not supported"), so draft streams carry no primer and
/// no event IDs at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_streams_are_not_primed() {
    let app = service(
        VersionDispatcher::new(Slow, MethodRouter::new().with_tools()),
        HttpConfig::new(),
    );
    let resp = app.oneshot(call_with_token(6)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the stream should terminate")
        .unwrap()
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.lines().all(|l| !l.starts_with("id:")),
        "no event IDs on a draft stream: {text:?}"
    );
}

// ---- a pushing handler upgrades; dropping the stream cancels it ----------------

/// Sets the flag when the in-flight call future is dropped before completing.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A raw service (below the dispatcher) that pushes one notification into its
/// request's channel and then parks forever — the only way it ends is by
/// being dropped.
#[derive(Clone)]
struct Parked {
    dropped: Arc<AtomicBool>,
}

impl tower::Service<McpRequest> for Parked {
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: McpRequest) -> Self::Future {
        let dropped = self.dropped.clone();
        Box::pin(async move {
            let JsonRpcMessage::Request(_) = &request.message else {
                return Ok(None);
            };
            let writer = request
                .extensions
                .get::<Peer>()
                .cloned()
                .expect("the endpoint attaches the request's own stream");
            writer
                .send(JsonRpcNotification::new("notifications/test/started", None).into())
                .await
                .expect("channel open");

            let _flag = DropFlag(dropped);
            std::future::pending::<()>().await;
            unreachable!("pending() never completes")
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_upgraded_stream_drops_the_call() {
    let dropped = Arc::new(AtomicBool::new(false));
    let app = service(
        Parked {
            dropped: dropped.clone(),
        },
        HttpConfig::new(),
    );

    let resp = app.oneshot(call_request(1)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"),
        "the pushed notification upgrades the response to SSE"
    );

    // The pushed notification is the stream's first event.
    let mut body = resp.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("an SSE frame should arrive")
        .expect("stream open")
        .expect("frame ok");
    let text = String::from_utf8_lossy(frame.data_ref().expect("data frame")).into_owned();
    assert!(text.contains("notifications/test/started"));
    assert!(!dropped.load(Ordering::SeqCst), "call is still in flight");

    // Client disconnect: dropping the body drops the stream state, which owns
    // the in-flight call — HTTP's cancellation signal.
    drop(body);
    for _ in 0..50 {
        if dropped.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("dropping the SSE stream should drop the in-flight call");
}

// ---- a long, quiet tool outlives the request deadline -----------------------------

/// Works for `.0` milliseconds without a word, then answers.
#[derive(Clone)]
struct Sleepy(u64);

impl McpServerCore for Sleepy {
    fn server_info(&self) -> Implementation {
        Implementation::new("sleepy", "0.1.0")
    }
}

impl WithTools for Sleepy {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "echo",
            serde_json::json!({"type":"object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        tokio::time::sleep(Duration::from_millis(self.0)).await;
        Ok(neutral::CallToolResult::text("built"))
    }
}

/// A tool that runs past the request deadline without emitting anything used
/// to be cut off with a bare `504` (its headers waited on its result), and the
/// work was cancelled. It works on stdio, so it has to work here: the response
/// becomes a stream once `sse_upgrade_after` passes, and the result arrives on
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_quiet_tool_outlives_the_request_deadline() {
    let app = service(
        VersionDispatcher::new(Sleepy(400), MethodRouter::new().with_tools()),
        HttpConfig::new()
            .with_request_timeout(Duration::from_millis(200))
            .with_sse_upgrade_after(Duration::from_millis(50))
            .with_sse_keepalive(Duration::from_millis(50)),
    );
    let resp = app.oneshot(call_request(8)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let events = all_sse_events(resp.into_body()).await;
    assert_eq!(events.len(), 1, "keep-alives are comments, not events");
    assert_eq!(events[0]["id"], 8);
    assert_eq!(events[0]["result"]["content"][0]["text"], "built");
}

/// When the deadline does pass before the response starts, the client gets a
/// JSON-RPC error body it can parse, not an empty `504`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passed_request_deadline_answers_a_json_rpc_error() {
    let app = service(
        VersionDispatcher::new(Sleepy(400), MethodRouter::new().with_tools()),
        HttpConfig::new()
            .with_request_timeout(Duration::from_millis(50))
            .with_sse_upgrade_after(Duration::from_secs(10)),
    );
    let resp = app.oneshot(call_request(9)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(v["error"]["code"].is_i64());
}

// ---- what a disconnect does to the call, per wire -----------------------------

/// Works for a second and records whether it got to the end. Long enough that
/// a slow runner still cancels it in time; the waits below outlast it.
#[derive(Clone, Default)]
struct Recorded {
    finished: Arc<AtomicBool>,
}

impl McpServerCore for Recorded {
    fn server_info(&self) -> Implementation {
        Implementation::new("recorded", "0.1.0")
    }
}

impl WithTools for Recorded {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "echo",
            serde_json::json!({"type":"object"}),
        )]))
    }

    /// Works for a second unless told to stop (cancellation is cooperative:
    /// a cancelled call's token fires and the handler stops its own way).
    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        tokio::select! {
            () = ctx.base.cancellation.cancelled() => {
                Err(McpError::internal("cancelled"))
            }
            () = tokio::time::sleep(Duration::from_secs(1)) => {
                self.finished.store(true, Ordering::SeqCst);
                Ok(neutral::CallToolResult::text("done"))
            }
        }
    }
}

fn recorded_app(server: Recorded) -> turbomcp_transport_http::HttpService {
    let dispatcher = VersionDispatcher::new(server, MethodRouter::new().with_tools());
    let terminator = dispatcher.session_terminator();
    service(
        dispatcher,
        HttpConfig::new()
            .with_sse_upgrade_after(Duration::from_millis(20))
            .with_session_terminator(Arc::new(terminator)),
    )
}

async fn open_session(app: &turbomcp_transport_http::HttpService) -> String {
    let resp = app.clone().oneshot(legacy_initialize()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned()
}

fn legacy_call(session: &str) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": { "name": "echo", "arguments": {} }
    });
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-session-id", session)
        .header("MCP-Protocol-Version", "2025-11-25")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// "Disconnection SHOULD NOT be interpreted as the client cancelling its
/// request" (2025-11-25). A dropped connection used to abort the tool halfway,
/// side effects and all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_call_survives_its_client_disconnecting() {
    let server = Recorded::default();
    let app = recorded_app(server.clone());
    let sid = open_session(&app).await;
    let resp = app.clone().oneshot(legacy_call(&sid)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp); // the client goes away mid-call
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        server.finished.load(Ordering::SeqCst),
        "the call ran to its end"
    );
}

/// 2026-07-28 reverses it: "the server MUST treat a client disconnect as
/// cancellation of that request".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stateless_call_stops_when_its_client_disconnects() {
    let server = Recorded::default();
    let app = recorded_app(server.clone());
    let resp = app.clone().oneshot(call_request(5)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !server.finished.load(Ordering::SeqCst),
        "the call was cancelled"
    );
}

/// A session that ends takes its running calls with it: nobody is left to
/// answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_session_cancels_its_running_calls() {
    let server = Recorded::default();
    let app = recorded_app(server.clone());
    let sid = open_session(&app).await;
    let resp = app.clone().oneshot(legacy_call(&sid)).await.unwrap();
    drop(resp);
    let delete = Request::builder()
        .method("DELETE")
        .uri("/mcp")
        .header("mcp-session-id", &sid)
        .header("MCP-Protocol-Version", "2025-11-25")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(delete).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !server.finished.load(Ordering::SeqCst),
        "the call was cancelled"
    );
}
