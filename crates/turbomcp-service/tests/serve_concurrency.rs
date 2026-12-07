//! The [`serve`] driver handles requests
//! concurrently behind a single ordered writer, applies in-flight backpressure,
//! and drains on graceful shutdown.
//!
//! These tests drive the real `serve_with` loop over an in-memory mock transport
//! and a controllable mock service, so they assert the *driver's* behavior
//! independent of any particular transport or dispatcher.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::{Semaphore, mpsc};
use tower::Service;
use turbomcp_core::{JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpRequest, RequestId};
use turbomcp_service::{CancellationToken, ProtocolError, ServeConfig, Transport, serve_with};

// ---- mock transport ----------------------------------------------------------

/// A [`Transport`] backed by two channels: `inbound` frames the driver reads,
/// `outbound` collects what it writes. Closing the inbound sender is EOF.
struct MockTransport {
    inbound: mpsc::Receiver<JsonRpcMessage>,
    outbound: mpsc::UnboundedSender<JsonRpcMessage>,
    /// When set, every `send` waits for a permit first, so a test can hold the
    /// driver inside a write and control when it completes.
    write_gate: Option<Arc<Semaphore>>,
    /// When set, counts the writes the driver has begun, gated or not.
    writes_begun: Option<Arc<AtomicUsize>>,
}

impl MockTransport {
    fn new(
        inbound: mpsc::Receiver<JsonRpcMessage>,
        outbound: mpsc::UnboundedSender<JsonRpcMessage>,
    ) -> Self {
        Self {
            inbound,
            outbound,
            write_gate: None,
            writes_begun: None,
        }
    }

    /// Make every write wait for a permit from `gate`.
    fn gated_writes(mut self, gate: Arc<Semaphore>) -> Self {
        self.write_gate = Some(gate);
        self
    }

    /// Count every write the driver begins in `begun`.
    fn counting_writes(mut self, begun: Arc<AtomicUsize>) -> Self {
        self.writes_begun = Some(begun);
        self
    }
}

impl Transport for MockTransport {
    type Error = std::io::Error;

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        if let Some(begun) = &self.writes_begun {
            begun.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(gate) = &self.write_gate {
            let permit = gate
                .acquire()
                .await
                .map_err(|_| std::io::Error::other("write gate closed"))?;
            permit.forget();
        }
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

/// What [`FaultyTransport::recv`] does once its scripted frames run out.
enum RecvTail {
    /// Fail with an I/O error (connection reset).
    Error,
    /// Hang forever (the peer goes silent).
    Pending,
}

/// A [`Transport`] that serves scripted frames, then errors or hangs on `recv`;
/// `send` can be made to fail unconditionally.
struct FaultyTransport {
    frames: std::collections::VecDeque<JsonRpcMessage>,
    tail: RecvTail,
    fail_sends: bool,
    outbound: mpsc::UnboundedSender<JsonRpcMessage>,
}

impl Transport for FaultyTransport {
    type Error = std::io::Error;

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        if self.fail_sends {
            return Err(std::io::Error::other("send failed"));
        }
        self.outbound
            .send(msg)
            .map_err(|_| std::io::Error::other("outbound closed"))
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        if let Some(f) = self.frames.pop_front() {
            return Ok(Some(f));
        }
        match self.tail {
            RecvTail::Error => Err(std::io::Error::other("connection reset by peer")),
            RecvTail::Pending => std::future::pending().await,
        }
    }

    async fn close(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

// ---- mock service ------------------------------------------------------------

/// Replies to every request after acquiring one permit from `gate` (so the test
/// controls when a handler may finish), bumping `started` when called.
#[derive(Clone)]
struct GatedService {
    gate: Arc<Semaphore>,
    started: Arc<AtomicUsize>,
    /// When set, this method skips the gate and replies immediately.
    fast_method: Option<&'static str>,
}

impl Service<McpRequest> for GatedService {
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: McpRequest) -> Self::Future {
        let msg = request.message;
        let gate = Arc::clone(&self.gate);
        let fast = self.fast_method;
        // Counted when the driver calls, which it does in arrival order on
        // the reader, so the count doesn't depend on when the runtime gets
        // round to polling each handler.
        if matches!(msg, JsonRpcMessage::Request(_)) {
            self.started.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async move {
            let JsonRpcMessage::Request(req) = msg else {
                return Ok(None);
            };
            if fast != Some(req.method.as_str()) {
                // Block until the test grants a permit.
                let _permit = gate.acquire().await.expect("gate open");
            }
            let reply = JsonRpcResponse::success(req.id, serde_json::json!({"method": req.method}));
            Ok(Some(reply.into()))
        })
    }
}

fn request(id: i64, method: &str) -> JsonRpcMessage {
    JsonRpcRequest::new(id, method, None).into()
}

fn reply_id(msg: &JsonRpcMessage) -> Option<RequestId> {
    match msg {
        JsonRpcMessage::Response(r) => r.id.clone(),
        _ => None,
    }
}

// ---- tests -------------------------------------------------------------------

/// A slow handler must not block a later fast request from completing first:
/// the reader keeps dispatching while the slow handler is parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_handlers_do_not_head_of_line_block() {
    let gate = Arc::new(Semaphore::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::new(AtomicUsize::new(0)),
        fast_method: Some("fast"),
    };

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));

    in_tx.send(request(1, "slow")).await.unwrap(); // gated
    in_tx.send(request(2, "fast")).await.unwrap(); // immediate

    // The fast reply (id 2) arrives while the slow handler is still gated.
    let first = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("a reply should arrive without releasing the gate")
        .unwrap();
    assert_eq!(reply_id(&first), Some(RequestId::from(2i64)));

    // Release the slow handler; its reply (id 1) now arrives.
    gate.add_permits(1);
    let second = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("slow reply should arrive once gated")
        .unwrap();
    assert_eq!(reply_id(&second), Some(RequestId::from(1i64)));

    drop(in_tx); // EOF
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// With `max_in_flight = 1`, a second application request is rejected while
/// the first owns capacity; the reader remains available for control traffic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backpressure_caps_in_flight() {
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: None,
    };

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let config = ServeConfig::new().with_max_in_flight(1);
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "a")).await.unwrap();
    // Reserving capacity precedes polling the spawned handler. Synchronize on
    // actual entry rather than assuming an overload response implies entry.
    tokio::time::timeout(Duration::from_secs(5), async {
        while started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first handler entered");
    in_tx.send(request(2, "b")).await.unwrap();

    // Capacity rejects new work while the first handler is still blocked.
    let rejected = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply_id(&rejected), Some(RequestId::from(2i64)));
    assert!(matches!(rejected, JsonRpcMessage::Response(r) if r.error.is_some()));
    assert_eq!(started.load(Ordering::SeqCst), 1);
    gate.add_permits(1);
    let first = out_rx.recv().await.unwrap();
    assert_eq!(reply_id(&first), Some(RequestId::from(1i64)));
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "rejected work never executes"
    );

    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// Firing the shutdown token stops the reader but lets an in-flight handler
/// finish and flush its reply within the drain window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_drains_in_flight() {
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: None,
    };

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let shutdown = CancellationToken::new();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_secs(5))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "slow")).await.unwrap();
    // Wait until the handler is actually running, then ask to shut down.
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown.cancel();

    // The handler finishes during the drain window; its reply is still flushed.
    gate.add_permits(1);
    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("in-flight reply should flush during drain")
        .unwrap();
    assert_eq!(reply_id(&reply), Some(RequestId::from(1i64)));

    driver.await.unwrap().expect("graceful shutdown is clean");
}

/// A drain that runs out of time while a reply is still being written ends
/// the connection cleanly, as one that runs out of time anywhere else does:
/// the deadline is the bound the caller asked for, not a transport failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_out_of_time_mid_write_is_still_a_clean_end() {
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: None,
    };
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    // No write ever completes: the client stopped reading.
    let transport = MockTransport::new(in_rx, out_tx).gated_writes(Arc::new(Semaphore::new(0)));
    let shutdown = CancellationToken::new();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_millis(200))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "slow")).await.unwrap();
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown.cancel();
    // The handler replies during the drain; writing the reply never ends.
    gate.add_permits(1);
    let ended = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("the drain deadline ends the connection")
        .unwrap();
    assert!(ended.is_ok(), "{ended:?}");
}

/// `drain_timeout` bounds the whole graceful shutdown, a write already going
/// when shutdown fires included: that write gets until the drain deadline, not
/// `write_timeout`. Here the client stopped reading, so the write never ends,
/// and the connection ends cleanly at the drain deadline, as it does when a
/// write sticks during the drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_stuck_when_shutdown_fires_ends_at_the_drain_deadline() {
    let service = GatedService {
        gate: Arc::new(Semaphore::new(0)),
        started: Arc::new(AtomicUsize::new(0)),
        fast_method: Some("fast"),
    };
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let begun = Arc::new(AtomicUsize::new(0));
    // No write ever completes: the client stopped reading.
    let transport = MockTransport::new(in_rx, out_tx)
        .gated_writes(Arc::new(Semaphore::new(0)))
        .counting_writes(Arc::clone(&begun));
    let shutdown = CancellationToken::new();
    // `write_timeout` keeps its 30 s default, far past the bound below.
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_millis(200))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "fast")).await.unwrap();
    // The reply reached the writer, and the driver is inside `transport.send`.
    while begun.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("the drain deadline ends the connection")
        .unwrap();
    assert!(ended.is_ok(), "{ended:?}");
}

/// Shutdown firing while a reply is *already being written* must not throw that
/// reply away.
///
/// The frame has left the outbound channel by then, so nothing else will ever
/// send it, and abandoning it also skipped the drain entirely: the driver
/// treated an unfinished write as a possibly-partial frame, aborted every
/// in-flight handler, and returned. On a busy server that is the ordinary
/// shutdown, not a rare one, because the outbound channel is rarely empty.
///
/// Holding the write open makes the interleaving deterministic; the same window
/// is what `graceful_shutdown_drains_in_flight` hits intermittently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_being_written_when_shutdown_fires_still_goes_out() {
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: None,
    };

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let writes = Arc::new(Semaphore::new(0));
    let transport = MockTransport::new(in_rx, out_tx).gated_writes(Arc::clone(&writes));
    let shutdown = CancellationToken::new();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_secs(5))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "slow")).await.unwrap();
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Let the handler finish. Its reply reaches the writer, which parks on the
    // write gate, so the driver is now inside `transport.send`.
    gate.add_permits(1);
    tokio::time::sleep(Duration::from_millis(50)).await;

    shutdown.cancel();
    writes.add_permits(8);

    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the in-flight write should complete")
        .expect("the reply should not be dropped on the floor");
    assert_eq!(reply_id(&reply), Some(RequestId::from(1i64)));
    driver.await.unwrap().expect("graceful shutdown is clean");
}

/// The drain holds under load, not just for one request: every handler that
/// finishes inside the window gets its reply out, and the driver still returns.
///
/// One in-flight request is the easy case. The defect this guards against only
/// needed the outbound channel to be non-empty when shutdown fired, which is
/// the normal state of a busy server and the hard case to reason about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shutdown_under_load_drains_every_reply() {
    const IN_FLIGHT: usize = 32;

    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: None,
    };

    let (in_tx, in_rx) = mpsc::channel(IN_FLIGHT);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let writes = Arc::new(Semaphore::new(0));
    let transport = MockTransport::new(in_rx, out_tx).gated_writes(Arc::clone(&writes));
    let shutdown = CancellationToken::new();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_secs(10))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    for id in 1..=IN_FLIGHT {
        in_tx.send(request(id as i64, "slow")).await.unwrap();
    }
    while started.load(Ordering::SeqCst) < IN_FLIGHT {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Release every handler while writes are still blocked, so one reply is
    // stuck in the writer and the rest queue up behind it. That is the state a
    // busy server is in when shutdown arrives, and cancelling now with an empty
    // outbound channel would test the easy path instead.
    gate.add_permits(IN_FLIGHT);
    tokio::time::sleep(Duration::from_millis(100)).await;
    shutdown.cancel();
    writes.add_permits(IN_FLIGHT);

    let mut seen = Vec::with_capacity(IN_FLIGHT);
    for _ in 0..IN_FLIGHT {
        let reply = tokio::time::timeout(Duration::from_secs(10), out_rx.recv())
            .await
            .expect("the drain should not stall")
            .expect("every in-flight reply should survive the drain");
        seen.push(reply_id(&reply).expect("replies carry an id"));
    }
    for id in 1..=IN_FLIGHT {
        let id = RequestId::from(id as i64);
        assert_eq!(
            seen.iter().filter(|seen| **seen == id).count(),
            1,
            "{id:?} should be answered exactly once"
        );
    }

    driver.await.unwrap().expect("graceful shutdown is clean");
}

/// A handler that never completes is aborted once the drain deadline passes;
/// the driver still returns promptly rather than hanging.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_aborts_stragglers_past_deadline() {
    let gate = Arc::new(Semaphore::new(0)); // never granted
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate,
        started: Arc::clone(&started),
        fast_method: None,
    };

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let shutdown = CancellationToken::new();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_millis(150))
        .with_shutdown(shutdown.clone());
    let driver = tokio::spawn(serve_with(transport, service, config));

    in_tx.send(request(1, "stuck")).await.unwrap();
    while started.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown.cancel();

    // Within roughly the drain timeout the driver returns, having aborted the
    // straggler; no reply is ever produced.
    let result = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver must return shortly after the drain deadline")
        .unwrap();
    result.expect("aborted-straggler shutdown is still a clean Ok");
    assert!(
        out_rx.try_recv().is_err(),
        "the stuck handler produced no reply"
    );
}

/// A hard `recv` failure (vs clean EOF) is fatal and surfaces as
/// [`ProtocolError::Transport`], not a clean `Ok`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_recv_error_surfaces_as_protocol_transport_error() {
    let service = GatedService {
        gate: Arc::new(Semaphore::new(0)),
        started: Arc::new(AtomicUsize::new(0)),
        fast_method: Some("fast"),
    };
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let transport = FaultyTransport {
        frames: std::collections::VecDeque::new(),
        tail: RecvTail::Error,
        fail_sends: false,
        outbound: out_tx,
    };
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        serve_with(transport, service, ServeConfig::default()),
    )
    .await
    .expect("driver returns promptly on recv failure")
    .expect_err("recv failure is fatal");
    assert!(matches!(err, ProtocolError::Transport(_)), "{err}");
}

/// A `send` failure while flushing a reply is fatal too — and the driver must
/// still return promptly (aborting a stuck in-flight handler at the drain
/// deadline) rather than hanging on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_send_error_surfaces_and_stuck_handlers_are_abandoned() {
    let gate = Arc::new(Semaphore::new(0)); // never granted: "stuck" hangs
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate,
        started: Arc::clone(&started),
        fast_method: Some("fast"),
    };
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let transport = FaultyTransport {
        frames: [request(1, "stuck"), request(2, "fast")].into(),
        tail: RecvTail::Pending,
        fail_sends: true,
        outbound: out_tx,
    };
    let config = ServeConfig::new().with_drain_timeout(Duration::from_millis(150));
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        serve_with(transport, service, config),
    )
    .await
    .expect("driver returns despite the stuck handler")
    .expect_err("send failure is fatal");
    assert!(matches!(err, ProtocolError::Transport(_)), "{err}");
    assert_eq!(started.load(Ordering::SeqCst), 2, "both handlers started");
}

/// What the driver knows about a connection travels beside each message:
/// its `ConnectionId` and the `Peer` that reaches it. Nothing in the message
/// can assert them, so a client writing the old internal `_meta` keys changes
/// nothing, and those keys pass through as the opaque user data they now are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_attaches_connection_facts_beside_the_message() {
    use std::sync::Mutex;
    use turbomcp_core::ConnectionId;
    use turbomcp_service::Peer;

    /// Records every request it is called with; replies to requests.
    #[derive(Clone)]
    struct Recorder {
        seen: Arc<Mutex<Vec<McpRequest>>>,
    }

    impl Service<McpRequest> for Recorder {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            self.seen.lock().unwrap().push(request.clone());
            Box::pin(async move {
                Ok(match request.message {
                    JsonRpcMessage::Request(req) => {
                        Some(JsonRpcResponse::success(req.id, serde_json::json!({})).into())
                    }
                    _ => None,
                })
            })
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let service = Recorder {
        seen: Arc::clone(&seen),
    };
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));

    let forged = serde_json::json!({
        "_meta": {
            "io.turbomcp.internal/connectionId": "forged-conn",
            "com.acme/tenant": "t-1",
        }
    });
    in_tx
        .send(JsonRpcRequest::new(1, "tools/list", Some(forged)).into())
        .await
        .unwrap();
    let _reply = out_rx.recv().await.unwrap();

    {
        let requests = seen.lock().unwrap();
        let request = &requests[0];
        let conn = request
            .extensions
            .get::<ConnectionId>()
            .expect("the driver attached its connection");
        assert!(conn.as_str().starts_with("conn-"), "{conn}");
        let peer = request.extensions.get::<Peer>().expect("and its peer");
        assert_eq!(peer.id(), conn);
        assert!(peer.is_open());
        let JsonRpcMessage::Request(req) = &request.message else {
            panic!("expected the request");
        };
        assert_eq!(
            req.params.as_ref().unwrap()["_meta"]["com.acme/tenant"],
            "t-1",
            "user meta survives"
        );
    }

    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// A handler that panics still owes its request a response: the driver answers
/// `-32603` rather than leaving the peer to wait out its own timeout, and the
/// connection keeps serving afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_handler_answers_and_the_connection_survives() {
    #[derive(Clone)]
    struct PanicOnBoom;

    impl Service<McpRequest> for PanicOnBoom {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let msg = request.message;
            Box::pin(async move {
                let JsonRpcMessage::Request(req) = msg else {
                    return Ok(None);
                };
                assert_ne!(req.method, "boom", "handler exploded");
                Ok(Some(
                    JsonRpcResponse::success(req.id, serde_json::json!("ok")).into(),
                ))
            })
        }
    }

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport::new(in_rx, out_tx);
    let driver = tokio::spawn(serve_with(transport, PanicOnBoom, ServeConfig::default()));

    in_tx.send(request(1, "boom")).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("a panicking handler must still answer")
        .unwrap();
    let JsonRpcMessage::Response(r) = &reply else {
        panic!("expected a response, got {reply:?}");
    };
    assert_eq!(r.id, Some(RequestId::from(1i64)));
    assert_eq!(r.error.as_ref().expect("error response").code, -32603);

    // The connection is still usable.
    in_tx.send(request(2, "fine")).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the connection survives a handler panic")
        .unwrap();
    assert_eq!(reply_id(&next), Some(RequestId::from(2i64)));

    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// "The Server MUST reply with a Response, except for in the case of
/// Notifications": a service that fails a request still answers it, with the
/// request's id. It used to be logged and dropped, so the peer waited out its
/// own timeout (an evicted legacy session on stdio did exactly this).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_service_still_answers_the_request() {
    #[derive(Clone)]
    struct Forgetful;

    impl Service<McpRequest> for Forgetful {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let _msg = request.message;
            Box::pin(async { Err(ProtocolError::UnknownSession("evicted".into())) })
        }
    }

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        Forgetful,
        ServeConfig::default(),
    ));

    in_tx.send(request(9, "tools/list")).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("a failed request is still answered")
        .unwrap();
    let JsonRpcMessage::Response(r) = &reply else {
        panic!("expected a response, got {reply:?}");
    };
    assert_eq!(r.id, Some(RequestId::from(9i64)));
    assert_eq!(
        r.error.as_ref().expect("an error").code,
        turbomcp_core::codes::NO_ACTIVE_SESSION
    );

    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// The service sees frames in the order they arrived. Each used to be called
/// from its own spawned task, in whatever order the runtime ran them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_service_is_called_in_arrival_order() {
    #[derive(Clone)]
    struct Recorder(Arc<std::sync::Mutex<Vec<RequestId>>>);

    impl Service<McpRequest> for Recorder {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let msg = request.message;
            if let JsonRpcMessage::Request(req) = &msg {
                self.0.lock().unwrap().push(req.id.clone());
            }
            Box::pin(async { Ok(None) })
        }
    }

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (in_tx, in_rx) = mpsc::channel(512);
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        Recorder(Arc::clone(&seen)),
        ServeConfig::default(),
    ));
    for id in 0..500 {
        in_tx.send(request(id, "x")).await.unwrap();
    }
    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");

    let expected: Vec<RequestId> = (0..500).map(RequestId::from).collect();
    assert_eq!(*seen.lock().unwrap(), expected);
}

/// A handler that floods its connection with notifications doesn't starve the
/// reader. When outbound was polled first, a queue that never emptied meant
/// `recv` never ran, so the peer's next frame (in practice, its
/// `notifications/cancelled` for the flooding handler) sat unread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_flood_does_not_starve_the_reader() {
    use std::sync::atomic::AtomicBool;
    use turbomcp_core::JsonRpcNotification;
    use turbomcp_service::Peer;

    /// `flood` pushes notifications through its peer until `stop`; anything
    /// else is answered at once.
    #[derive(Clone)]
    struct Flooder {
        stop: Arc<AtomicBool>,
    }

    impl Service<McpRequest> for Flooder {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let stop = Arc::clone(&self.stop);
            let peer = request.extensions.get::<Peer>().cloned();
            Box::pin(async move {
                let JsonRpcMessage::Request(req) = request.message else {
                    return Ok(None);
                };
                if req.method == "flood" {
                    let peer = peer.expect("the driver attaches a peer");
                    while !stop.load(Ordering::SeqCst) {
                        let note = JsonRpcNotification::new("notifications/message", None);
                        if peer.send(note.into()).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Some(
                    JsonRpcResponse::success(req.id, serde_json::json!({})).into(),
                ))
            })
        }
    }

    // Writes slower than the handler produces, so the outbound queue never
    // empties: the condition that starved the reader.
    let pace = Arc::new(Semaphore::new(0));
    let pacer = {
        let pace = Arc::clone(&pace);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                pace.add_permits(1);
            }
        })
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx).gated_writes(pace),
        Flooder {
            stop: Arc::clone(&stop),
        },
        ServeConfig::new().with_max_in_flight(16),
    ));

    in_tx.send(request(1, "flood")).await.unwrap();
    // Wait for the flood to be under way before the frame it must not starve.
    assert!(matches!(
        out_rx.recv().await,
        Some(JsonRpcMessage::Notification(_))
    ));
    in_tx.send(request(2, "ping")).await.unwrap();

    let answered = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = out_rx.recv().await {
            if reply_id(&msg) == Some(RequestId::from(2)) {
                return;
            }
        }
        panic!("the driver stopped writing");
    })
    .await;
    stop.store(true, Ordering::SeqCst);
    assert!(answered.is_ok(), "the ping was never read during the flood");

    drop(in_tx);
    tokio::spawn(async move { while out_rx.recv().await.is_some() {} });
    driver.await.unwrap().expect("clean shutdown on EOF");
    pacer.abort();
}

/// Takes 20 ms over each notification; answers requests at once.
#[derive(Clone)]
struct SlowNotifications;

impl Service<McpRequest> for SlowNotifications {
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: McpRequest) -> Self::Future {
        Box::pin(async move {
            match request.message {
                JsonRpcMessage::Request(req) => Ok(Some(
                    JsonRpcResponse::success(req.id, serde_json::json!({})).into(),
                )),
                _ => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok(None)
                }
            }
        })
    }
}

/// A burst of control messages larger than the control budget pauses the
/// reader instead of ending the connection. On a single-threaded runtime the
/// reader used to spawn its way through the budget before any of those tasks
/// ran, then hang up on the next notification — taking every call the client
/// had *not* cancelled with it, at the moment it cancelled the rest.
#[tokio::test(flavor = "current_thread")]
async fn a_control_burst_backpressures_instead_of_disconnecting() {
    let (in_tx, in_rx) = mpsc::channel(32);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    for _ in 0..10 {
        in_tx
            .send(
                turbomcp_core::JsonRpcNotification::new(
                    "notifications/cancelled",
                    Some(serde_json::json!({ "requestId": 1 })),
                )
                .into(),
            )
            .await
            .unwrap();
    }
    in_tx.send(request(7, "after")).await.unwrap();
    let config = ServeConfig::new().with_max_control_in_flight(2);
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        SlowNotifications,
        config,
    ));

    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("the request behind the burst is answered")
        .unwrap();
    assert_eq!(reply_id(&reply), Some(RequestId::from(7i64)));
    drop(in_tx);
    driver
        .await
        .unwrap()
        .expect("the connection survived the burst");
}

/// `ping` "MUST respond promptly": a server whose application budget is spent
/// on long calls still answers it, from the control budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ping_is_answered_at_capacity() {
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let service = GatedService {
        gate: Arc::clone(&gate),
        started: Arc::clone(&started),
        fast_method: Some("ping"),
    };
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let config = ServeConfig::new().with_max_in_flight(1);
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        service,
        config,
    ));

    in_tx.send(request(1, "slow")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the slow call holds the only slot");
    in_tx.send(request(2, "ping")).await.unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("ping answered")
        .unwrap();
    assert_eq!(reply_id(&pong), Some(RequestId::from(2i64)));
    assert!(
        matches!(&pong, JsonRpcMessage::Response(r) if r.error.is_none()),
        "{pong:?}"
    );

    gate.add_permits(1);
    drop(in_tx);
    driver.await.unwrap().expect("clean shutdown on EOF");
}

/// Waits on the connection's `ConnectionClosed` token and records that it saw
/// it fire.
#[derive(Clone)]
struct WatchesClose {
    saw_close: Arc<AtomicUsize>,
}

impl Service<McpRequest> for WatchesClose {
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: McpRequest) -> Self::Future {
        let closed = request
            .extensions
            .get::<turbomcp_core::ConnectionClosed>()
            .cloned();
        let saw_close = Arc::clone(&self.saw_close);
        Box::pin(async move {
            if let Some(closed) = closed {
                closed.0.cancelled().await;
                saw_close.fetch_add(1, Ordering::SeqCst);
            }
            Ok(None)
        })
    }
}

/// A peer that hangs up and leaves a call running: after the EOF grace the
/// call sees its connection close, instead of running out the drain deadline
/// ("servers SHOULD exit promptly when their standard input is closed").
/// Calls that answer within the grace still get their answer out: a script
/// that writes its requests and closes stdin still reads stdout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eof_cancels_what_is_in_flight() {
    let saw_close = Arc::new(AtomicUsize::new(0));
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let config = ServeConfig::new()
        .with_drain_timeout(Duration::from_secs(30))
        .with_eof_grace(Duration::from_millis(100));
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        WatchesClose {
            saw_close: Arc::clone(&saw_close),
        },
        config,
    ));
    in_tx.send(request(1, "long")).await.unwrap();
    drop(in_tx);
    tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("exits promptly, well inside the drain deadline")
        .unwrap()
        .expect("clean EOF");
    assert_eq!(saw_close.load(Ordering::SeqCst), 1);
}

/// A layer that is not ready (a saturated `ConcurrencyLimit`, a `Buffer`, a
/// `RateLimit`) holds the reader instead of letting later frames overtake the
/// one it holds. The held frame used to be called from a spawned task, so a
/// `notifications/cancelled` read after it was called first, matched nothing,
/// and the request it cancelled ran to completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_that_is_not_ready_keeps_frames_in_arrival_order() {
    use std::sync::atomic::AtomicBool;
    use turbomcp_core::JsonRpcNotification;

    /// Not ready for the first frame until the test opens `gate`; ready at
    /// once for every other frame. Records each method it is called with.
    #[derive(Clone)]
    struct HoldsTheFirst {
        first: Arc<AtomicBool>,
        open: Arc<AtomicBool>,
        waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        /// Whether this clone holds the first frame, decided at its first poll.
        held: Option<bool>,
    }

    impl Service<McpRequest> for HoldsTheFirst {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            let held = *self
                .held
                .get_or_insert_with(|| self.first.swap(false, Ordering::SeqCst));
            if held && !self.open.load(Ordering::SeqCst) {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let method = match &request.message {
                JsonRpcMessage::Request(r) => r.method.clone(),
                JsonRpcMessage::Notification(n) => n.method.clone(),
                JsonRpcMessage::Response(_) => "response".into(),
            };
            self.seen.lock().unwrap().push(method);
            Box::pin(async { Ok(None) })
        }
    }

    let open = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(std::sync::Mutex::new(None::<std::task::Waker>));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, _out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        HoldsTheFirst {
            first: Arc::new(AtomicBool::new(true)),
            open: Arc::clone(&open),
            waker: Arc::clone(&waker),
            seen: Arc::clone(&seen),
            held: None,
        },
        ServeConfig::default(),
    ));

    in_tx.send(request(7, "tools/call")).await.unwrap();
    in_tx
        .send(
            JsonRpcNotification::new(
                "notifications/cancelled",
                Some(serde_json::json!({ "requestId": 7 })),
            )
            .into(),
        )
        .await
        .unwrap();
    // Time for the driver to read the cancellation, if it would.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing is called while the first frame waits for readiness"
    );
    open.store(true, Ordering::SeqCst);
    if let Some(waker) = waker.lock().unwrap().take() {
        waker.wake();
    }

    drop(in_tx);
    tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("the held frame is released once the service is ready")
        .unwrap()
        .expect("clean shutdown on EOF");
    assert_eq!(
        *seen.lock().unwrap(),
        ["tools/call", "notifications/cancelled"]
    );
}

/// A service error reaches the client as a JSON-RPC error with its code and
/// a generic message, as it does over HTTP: a layer that wraps a database
/// or an upstream call puts its connection string or hostname in the
/// error's text, which belongs in the log, not on the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_error_reaches_the_client_without_its_detail() {
    #[derive(Clone)]
    struct Failing;

    impl Service<McpRequest> for Failing {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _request: McpRequest) -> Self::Future {
            Box::pin(async {
                Err(ProtocolError::Internal(
                    "connect postgres://admin:hunter2@db.internal:5432 refused".into(),
                ))
            })
        }
    }

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport::new(in_rx, out_tx),
        Failing,
        ServeConfig::default(),
    ));
    in_tx.send(request(1, "tools/call")).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("an answer")
        .expect("open");
    let JsonRpcMessage::Response(reply) = reply else {
        panic!("a response: {reply:?}");
    };
    let error = reply.error.expect("an error");
    assert_eq!(error.code, turbomcp_core::codes::INTERNAL_ERROR);
    assert_eq!(error.message, "internal error");
    drop(in_tx);
    driver.await.unwrap().unwrap();
}
