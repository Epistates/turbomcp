//! Cancellation wiring: `notifications/cancelled` through the
//! `serve` driver fires the in-flight request's token, the handler's
//! `ctx.cancellation` observes it, and the response is suppressed — while
//! finished, unknown, and cross-connection requests are unaffected
//! (cancellation spec §Behavior Requirements).

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tower::{Service, ServiceExt};
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    McpResult, RequestId, meta,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_service::{ServeConfig, Transport, serve_with};

// ---- mock transport (same shape as the -service driver tests) -----------------

struct MockTransport {
    inbound: mpsc::Receiver<JsonRpcMessage>,
    outbound: mpsc::UnboundedSender<JsonRpcMessage>,
}

impl Transport for MockTransport {
    type Error = std::io::Error;

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        self.outbound
            .send(msg)
            .map_err(|_| std::io::Error::other("outbound closed"))
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        Ok(self.inbound.recv().await)
    }

    async fn close(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

// ---- server under test ---------------------------------------------------------

/// `block` parks until its context token fires (signalling `cancelled` on the
/// way out via the test channel); `slow` answers after 300ms; `fast` answers
/// immediately.
#[derive(Clone)]
struct Blocker {
    /// Receives `()` once the blocked handler has started.
    started: mpsc::UnboundedSender<()>,
    /// Receives `()` when the blocked handler's `ctx.cancellation` fires.
    cancelled: mpsc::UnboundedSender<()>,
}

impl McpServerCore for Blocker {
    fn server_info(&self) -> Implementation {
        Implementation::new("blocker", "0.1.0")
    }
}

impl WithTools for Blocker {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("block", serde_json::json!({"type":"object"})),
            neutral::Tool::new("fast", serde_json::json!({"type":"object"})),
            neutral::Tool::new("slow", serde_json::json!({"type":"object"})),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if params.name == "block" {
            let _ = self.started.send(());
            // The dispatcher drops this future on cancellation; the spawned
            // watcher proves the *token itself* fired (so detached work a
            // handler spawned would also see it).
            let token = ctx.base.cancellation.clone();
            let cancelled = self.cancelled.clone();
            tokio::spawn(async move {
                token.cancelled().await;
                let _ = cancelled.send(());
            });
            // Park forever; only cancellation ends this call.
            Notify::new().notified().await;
            unreachable!("the blocked tool never completes");
        }
        if params.name == "slow" {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(neutral::CallToolResult::text("fast-result"))
    }
}

struct Harness {
    in_tx: mpsc::Sender<JsonRpcMessage>,
    out_rx: mpsc::UnboundedReceiver<JsonRpcMessage>,
    started: mpsc::UnboundedReceiver<()>,
    cancelled: mpsc::UnboundedReceiver<()>,
    driver: tokio::task::JoinHandle<Result<(), turbomcp_service::ProtocolError>>,
}

fn spawn_harness() -> Harness {
    let (started_tx, started) = mpsc::unbounded_channel();
    let (cancelled_tx, cancelled) = mpsc::unbounded_channel();
    let service = VersionDispatcher::new(
        Blocker {
            started: started_tx,
            cancelled: cancelled_tx,
        },
        MethodRouter::new().with_tools(),
    );
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport {
        inbound: in_rx,
        outbound: out_tx,
    };
    let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));
    Harness {
        in_tx,
        out_rx,
        started,
        cancelled,
        driver,
    }
}

fn call_tool(id: i64, name: &str) -> JsonRpcMessage {
    JsonRpcRequest::new(
        id,
        "tools/call",
        Some(json!({
            "name": name,
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        })),
    )
    .into()
}

fn cancelled_note(request_id: Value) -> JsonRpcMessage {
    JsonRpcNotification::new(
        "notifications/cancelled",
        Some(json!({ "requestId": request_id, "reason": "test says stop" })),
    )
    .into()
}

async fn recv_reply(rx: &mut mpsc::UnboundedReceiver<JsonRpcMessage>) -> JsonRpcResponse {
    let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a reply should arrive")
        .expect("outbound open");
    match msg {
        JsonRpcMessage::Response(r) => r,
        other => panic!("expected a response, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_request_fires_token_and_suppresses_response() {
    let mut h = spawn_harness();

    h.in_tx.send(call_tool(1, "block")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), h.started.recv())
        .await
        .expect("blocked handler should start")
        .unwrap();

    h.in_tx.send(cancelled_note(json!(1))).await.unwrap();

    // The handler's own token observed the cancellation…
    tokio::time::timeout(Duration::from_secs(5), h.cancelled.recv())
        .await
        .expect("ctx.cancellation should fire")
        .unwrap();

    // …and the next outbound frame is the LATER request's reply: nothing was
    // ever written for the cancelled id 1 (the writer is ordered, so a
    // suppressed response simply never appears ahead of id 2).
    h.in_tx.send(call_tool(2, "fast")).await.unwrap();
    let reply = recv_reply(&mut h.out_rx).await;
    assert_eq!(reply.id, Some(RequestId::from(2i64)));
    assert!(reply.error.is_none());

    drop(h.in_tx);
    h.driver.await.unwrap().expect("clean shutdown on EOF");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_after_completion_and_unknown_ids_are_ignored() {
    let mut h = spawn_harness();

    // A request that already finished…
    h.in_tx.send(call_tool(1, "fast")).await.unwrap();
    let reply = recv_reply(&mut h.out_rx).await;
    assert_eq!(reply.id, Some(RequestId::from(1i64)));

    // …and one that never existed: both cancels are silently ignored.
    h.in_tx.send(cancelled_note(json!(1))).await.unwrap();
    h.in_tx.send(cancelled_note(json!(999))).await.unwrap();
    h.in_tx
        .send(cancelled_note(json!("not-seen")))
        .await
        .unwrap();

    h.in_tx.send(call_tool(2, "fast")).await.unwrap();
    let reply = recv_reply(&mut h.out_rx).await;
    assert_eq!(reply.id, Some(RequestId::from(2i64)));
    assert!(reply.error.is_none());

    drop(h.in_tx);
    h.driver.await.unwrap().expect("clean shutdown on EOF");
}

/// Without a driver in front (no connection identity), the dispatcher accepts
/// the notification but fires nothing — the cross-connection / sessionless
/// (HTTP) posture, where stream-close is the only cancellation signal.
#[tokio::test]
async fn cancelled_without_connection_identity_is_inert() {
    let (started_tx, _started) = mpsc::unbounded_channel();
    let (cancelled_tx, mut cancelled) = mpsc::unbounded_channel();
    let mut svc = VersionDispatcher::new(
        Blocker {
            started: started_tx,
            cancelled: cancelled_tx,
        },
        MethodRouter::new().with_tools(),
    );

    // A connection id written into `_meta` is not a connection: the scope
    // comes from what the transport attaches, and nothing was attached here.
    let mut note = cancelled_note(json!(1));
    meta::set_request_meta(
        &mut note,
        "io.turbomcp.internal/connectionId",
        json!("conn-1"),
    );
    let out = svc.ready().await.unwrap().call(note.into()).await.unwrap();
    assert!(out.is_none(), "notifications never produce a reply");
    assert!(
        cancelled.try_recv().is_err(),
        "no token may fire without a matching in-flight registration"
    );
}

/// A cancellation written right behind its request, before the request has
/// had a chance to run, still cancels it. The driver calls the service in
/// arrival order and the dispatcher registers the request inside `call`, so
/// the cancel always finds it. It used to register on the future's first
/// poll, and tokio runs the most recently spawned task first: the cancel ran
/// first, found nothing, and the request answered anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_right_behind_its_request_still_cancels_it() {
    for _ in 0..5 {
        let mut h = spawn_harness();
        h.in_tx.send(call_tool(1, "slow")).await.unwrap();
        h.in_tx.send(cancelled_note(json!(1))).await.unwrap();
        h.in_tx.send(call_tool(2, "fast")).await.unwrap();

        let reply = recv_reply(&mut h.out_rx).await;
        assert_eq!(reply.id, Some(RequestId::from(2i64)));
        // Well past the slow tool's 300ms: a lost cancel would answer by now.
        let late = tokio::time::timeout(Duration::from_millis(600), h.out_rx.recv()).await;
        assert!(late.is_err(), "the cancelled request answered: {late:?}");

        drop(h.in_tx);
        h.driver.await.unwrap().expect("clean shutdown on EOF");
    }
}

/// Ignores its cancellation: `stubborn` answers after 400 ms, and
/// `panics_late` panics after 150 ms.
#[derive(Clone)]
struct Stubborn {
    started: mpsc::UnboundedSender<()>,
}

impl McpServerCore for Stubborn {
    fn server_info(&self) -> Implementation {
        Implementation::new("stubborn", "0.1.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for Stubborn {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("stubborn", json!({"type":"object"})),
            neutral::Tool::new("panics_late", json!({"type":"object"})),
            neutral::Tool::new("fast", json!({"type":"object"})),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        match params.name.as_str() {
            "stubborn" => {
                let _ = self.started.send(());
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            "panics_late" => {
                let _ = self.started.send(());
                tokio::time::sleep(Duration::from_millis(150)).await;
                panic!("the handler panics as it stops");
            }
            _ => {}
        }
        Ok(neutral::CallToolResult::text("done"))
    }
}

/// A cancelled request gets no response however its handler ends: past the
/// server's call timeout while it stops, or by panicking as it stops. Each
/// used to be answered (a `-32000` timeout error, a `-32603` from the panic
/// guard) after the client had cancelled it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_call_stays_unanswered_however_its_handler_ends() {
    use turbomcp_server::IntoServerBuilder as _;
    for tool in ["stubborn", "panics_late"] {
        let (started_tx, mut started) = mpsc::unbounded_channel();
        let service = Stubborn {
            started: started_tx,
        }
        .into_server()
        .with_call_timeout(Duration::from_millis(150))
        .build();
        let (in_tx, in_rx) = mpsc::channel(8);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let transport = MockTransport {
            inbound: in_rx,
            outbound: out_tx,
        };
        let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));

        in_tx.send(call_tool(1, tool)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), started.recv())
            .await
            .expect("the handler starts")
            .unwrap();
        in_tx.send(cancelled_note(json!(1))).await.unwrap();
        // Past the call timeout, and past the panic.
        tokio::time::sleep(Duration::from_millis(300)).await;

        in_tx.send(call_tool(2, "fast")).await.unwrap();
        let reply = recv_reply(&mut out_rx).await;
        assert_eq!(
            reply.id,
            Some(RequestId::from(2i64)),
            "{tool}: the cancelled call was answered: {reply:?}"
        );

        drop(in_tx);
        driver.await.unwrap().expect("clean shutdown on EOF");
    }
}

/// Not ready for the first frame it sees until 100 ms have passed, as a
/// saturated `ConcurrencyLimit` is; ready at once for every other frame.
struct SlowToReadyOnce<S> {
    inner: S,
    first: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hold: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    decided: bool,
}

impl<S: Clone> Clone for SlowToReadyOnce<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            first: std::sync::Arc::clone(&self.first),
            hold: None,
            decided: false,
        }
    }
}

impl<S> Service<turbomcp_core::McpRequest> for SlowToReadyOnce<S>
where
    S: Service<turbomcp_core::McpRequest>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        if !self.decided {
            self.decided = true;
            if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.hold = Some(Box::pin(tokio::time::sleep(Duration::from_millis(100))));
            }
        }
        if let Some(hold) = self.hold.as_mut() {
            std::task::ready!(hold.as_mut().poll(cx));
            self.hold = None;
        }
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: turbomcp_core::McpRequest) -> Self::Future {
        self.inner.call(request)
    }
}

/// A layer that is not ready for a request (a saturated concurrency limit)
/// doesn't let the cancellation behind it overtake it: the cancellation still
/// cancels. The held request used to wait in a spawned task while the reader
/// called the cancellation, which found nothing in flight, so the request
/// answered anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_behind_a_request_a_layer_holds_still_cancels_it() {
    let (started_tx, _started) = mpsc::unbounded_channel();
    let (cancelled_tx, _cancelled) = mpsc::unbounded_channel();
    let service = SlowToReadyOnce {
        inner: VersionDispatcher::new(
            Blocker {
                started: started_tx,
                cancelled: cancelled_tx,
            },
            MethodRouter::new().with_tools(),
        ),
        first: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        hold: None,
        decided: false,
    };
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport {
        inbound: in_rx,
        outbound: out_tx,
    };
    let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));

    in_tx.send(call_tool(1, "slow")).await.unwrap();
    in_tx.send(cancelled_note(json!(1))).await.unwrap();
    in_tx.send(call_tool(2, "fast")).await.unwrap();

    let reply = recv_reply(&mut out_rx).await;
    assert_eq!(reply.id, Some(RequestId::from(2i64)));
    // Well past the hold and the slow tool's 300ms: a lost cancel would
    // answer by now.
    let late = tokio::time::timeout(Duration::from_millis(700), out_rx.recv()).await;
    assert!(late.is_err(), "the cancelled request answered: {late:?}");

    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}
