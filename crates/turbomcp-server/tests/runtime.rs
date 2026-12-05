//! The server runtime (`ServerBuilder::layer` / `serve`): what it wires on a
//! connection that the lower-level drivers leave to the caller.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::mpsc;
use tower::{Layer, Service};
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, McpRequest, McpResult,
    SessionId,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ExpiredSession, IntoServerBuilder, ListToolsContext, McpServerCore,
    MethodRouter, SessionBackend, SessionError, SessionState, SessionStore, WithTools,
};
use turbomcp_service::{CancellationToken, Pipe, ServeConfig, Transport};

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

fn pipe() -> (
    MockTransport,
    mpsc::Sender<JsonRpcMessage>,
    mpsc::UnboundedReceiver<JsonRpcMessage>,
) {
    let (in_tx, inbound) = mpsc::channel(8);
    let (outbound, out_rx) = mpsc::unbounded_channel();
    (MockTransport { inbound, outbound }, in_tx, out_rx)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<JsonRpcMessage>) -> JsonRpcMessage {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame arrives")
        .expect("outbound open")
}

/// Tools, registered through [`McpServerCore::register`] the way `#[server]`
/// does it.
#[derive(Clone)]
struct Echo;

impl McpServerCore for Echo {
    fn server_info(&self) -> Implementation {
        Implementation::new("echo", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for Echo {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "echo",
            json!({"type": "object", "properties": {}}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("echoed"))
    }
}

fn initialize() -> JsonRpcMessage {
    JsonRpcRequest::new(
        0,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "runtime-test", "version": "1" },
        })),
    )
    .into()
}

/// A generic helper sees the trait's `into_server`, which used to be an empty
/// router: every server built through one had no tools.
#[tokio::test]
async fn into_server_registers_capabilities_in_generic_code() {
    fn build<S: McpServerCore>(server: S) -> turbomcp_server::ServerBuilder<S> {
        server.into_server()
    }
    let (transport, in_tx, mut out_rx) = pipe();
    let serving = tokio::spawn(build(Echo).serve(transport));
    in_tx.send(initialize()).await.unwrap();
    let JsonRpcMessage::Response(init) = next(&mut out_rx).await else {
        panic!("expected the handshake response");
    };
    let result = init.result.unwrap();
    assert!(
        result["capabilities"]["tools"].is_object(),
        "the tools capability is advertised: {result}"
    );
    drop(in_tx);
    serving.await.unwrap().unwrap();
}

/// At shutdown a live `subscriptions/listen` gets its closing response. The
/// drivers used to be cancelled on the same token as the close, so the
/// response raced the drain that unregisters the writer it goes out on, and
/// stdio never sent it at all.
#[tokio::test]
async fn shutdown_answers_listen_before_the_connection_drains() {
    let (transport, in_tx, mut out_rx) = pipe();
    let shutdown = CancellationToken::new();
    let serving = tokio::spawn(Echo.into_server().serve(
        Pipe::new(transport).with_config(ServeConfig::new().with_shutdown(shutdown.clone())),
    ));
    let listen: JsonRpcMessage = JsonRpcRequest::new(
        7,
        "subscriptions/listen",
        Some(json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
            "notifications": { "toolsListChanged": true },
        })),
    )
    .into();
    in_tx.send(listen).await.unwrap();
    assert!(
        matches!(next(&mut out_rx).await, JsonRpcMessage::Notification(_)),
        "the listen is acknowledged"
    );

    shutdown.cancel();
    let JsonRpcMessage::Response(closing) = next(&mut out_rx).await else {
        panic!("expected the listen's closing response");
    };
    assert_eq!(closing.id, Some(7.into()));
    assert!(closing.error.is_none(), "{closing:?}");
    serving.await.unwrap().unwrap();
}

/// A stateful session belongs to its connection: when the connection ends,
/// so does the session. Nothing ended it before, so every stdio or WebSocket
/// client that ever connected stayed in the store until LRU eviction.
#[tokio::test]
async fn a_connections_session_ends_with_the_connection() {
    #[derive(Default)]
    struct Counting {
        inner: SessionStore,
        inserts: AtomicUsize,
        removes: AtomicUsize,
    }

    #[async_trait]
    impl SessionBackend for Counting {
        async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
            self.inserts.fetch_add(1, Ordering::SeqCst);
            SessionBackend::insert(&self.inner, id, state).await
        }
        async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
            SessionBackend::get(&self.inner, id).await
        }
        async fn update(
            &self,
            id: &SessionId,
            change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
        ) -> Result<bool, SessionError> {
            SessionBackend::update(&self.inner, id, change).await
        }
        async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
            self.removes.fetch_add(1, Ordering::SeqCst);
            SessionBackend::remove(&self.inner, id).await
        }
        async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError> {
            SessionBackend::sweep_expired(&self.inner).await
        }
    }

    let sessions = Arc::new(Counting::default());
    let (transport, in_tx, mut out_rx) = pipe();
    let serving = tokio::spawn(
        Echo.into_server()
            .with_session_backend(Arc::clone(&sessions) as Arc<dyn SessionBackend>)
            .serve(transport),
    );
    in_tx.send(initialize()).await.unwrap();
    assert!(matches!(next(&mut out_rx).await, JsonRpcMessage::Response(r) if !r.is_error()));
    assert_eq!(sessions.inserts.load(Ordering::SeqCst), 1);

    drop(in_tx);
    serving.await.unwrap().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while sessions.removes.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the session outlived its connection"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Middleware sits inside the session adapter, so it sees a stateful
/// request with its session already attached.
#[tokio::test]
async fn layers_see_the_session_the_connection_established() {
    #[derive(Clone)]
    struct Spy<S> {
        inner: S,
        saw: Arc<Mutex<Vec<(String, bool)>>>,
    }

    impl<S: Service<McpRequest>> Service<McpRequest> for Spy<S> {
        type Response = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            if let JsonRpcMessage::Request(r) = &request.message {
                self.saw
                    .lock()
                    .unwrap()
                    .push((r.method.clone(), request.extensions.contains::<SessionId>()));
            }
            self.inner.call(request)
        }
    }

    #[derive(Clone)]
    struct SpyLayer(Arc<Mutex<Vec<(String, bool)>>>);

    impl<S> Layer<S> for SpyLayer {
        type Service = Spy<S>;
        fn layer(&self, inner: S) -> Spy<S> {
            Spy {
                inner,
                saw: Arc::clone(&self.0),
            }
        }
    }

    let saw = Arc::new(Mutex::new(Vec::new()));
    let (transport, in_tx, mut out_rx) = pipe();
    let serving = tokio::spawn(
        Echo.into_server()
            .layer(SpyLayer(Arc::clone(&saw)))
            .serve(transport),
    );
    in_tx.send(initialize()).await.unwrap();
    next(&mut out_rx).await;
    in_tx
        .send(JsonRpcRequest::new(1, "tools/list", None).into())
        .await
        .unwrap();
    let JsonRpcMessage::Response(list) = next(&mut out_rx).await else {
        panic!("expected the list");
    };
    assert!(list.error.is_none(), "{list:?}");
    drop(in_tx);
    serving.await.unwrap().unwrap();

    assert_eq!(
        *saw.lock().unwrap(),
        [
            ("initialize".to_owned(), true),
            ("tools/list".to_owned(), true)
        ]
    );
}

/// Records every session ending it hears of.
#[derive(Default)]
struct Endings(Mutex<Vec<(turbomcp_service::SessionEndReason, String)>>);

impl turbomcp_service::SessionObserver for Endings {
    fn session_ended(&self, session: &turbomcp_service::EndedSession<'_>) {
        self.0
            .lock()
            .unwrap()
            .push((session.reason, session.protocol_version.to_string()));
    }
}

async fn wait_for(endings: &Endings, n: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while endings.0.lock().unwrap().len() < n {
        assert!(tokio::time::Instant::now() < deadline, "no session ending");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A session observer hears a connection's session end when the connection
/// closes, and an idle one end when it expires.
#[tokio::test]
async fn the_session_observer_hears_how_sessions_end() {
    use turbomcp_service::SessionEndReason;

    let endings = Arc::new(Endings::default());
    let (transport, in_tx, mut out_rx) = pipe();
    let serving = tokio::spawn(
        Echo.into_server()
            .with_session_observer(
                Arc::clone(&endings) as Arc<dyn turbomcp_service::SessionObserver>
            )
            .serve(transport),
    );
    in_tx.send(initialize()).await.unwrap();
    assert!(matches!(next(&mut out_rx).await, JsonRpcMessage::Response(r) if !r.is_error()));
    drop(in_tx);
    serving.await.unwrap().unwrap();
    wait_for(&endings, 1).await;
    assert_eq!(
        endings.0.lock().unwrap()[0],
        (SessionEndReason::Closed, "2025-11-25".to_owned())
    );

    // Expiry is noticed where sessions are minted, at the next `initialize`.
    let endings = Arc::new(Endings::default());
    let dispatcher = Echo
        .into_server()
        .with_session_idle_timeout(Duration::from_millis(100))
        .with_session_observer(Arc::clone(&endings) as Arc<dyn turbomcp_service::SessionObserver>)
        .build();
    for _ in 0..2 {
        let mut adapter = turbomcp_server::LegacySessionAdapter::new(dispatcher.clone());
        let out = tower::ServiceExt::ready(&mut adapter)
            .await
            .unwrap()
            .call(McpRequest::new(initialize()))
            .await
            .unwrap();
        assert!(matches!(out, Some(JsonRpcMessage::Response(r)) if !r.is_error()));
        // An adapter built with `new` leaves its session to the store, so
        // dropping it ends nothing: the store's idle clock has to.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    wait_for(&endings, 1).await;
    assert_eq!(endings.0.lock().unwrap()[0].0, SessionEndReason::Expired);
}

/// The owner's own requests keep its session alive, a `GET` stream's
/// ownership check included; only a stranger's probe must not. A listen-only
/// client that reconnects its stream would otherwise lose its session at the
/// idle timeout while it is still there.
#[tokio::test]
async fn an_owner_check_keeps_the_owners_session_alive() {
    use turbomcp_service::SessionTerminator as _;
    let dispatcher = Echo
        .into_server()
        .with_session_idle_timeout(Duration::from_millis(300))
        .build();
    let terminator = dispatcher.session_terminator();
    let session = SessionId::new("kept-alive");
    let mut svc = dispatcher.clone();
    let out = tower::ServiceExt::ready(&mut svc)
        .await
        .unwrap()
        .call(McpRequest::new(initialize()).with(session.clone()))
        .await
        .unwrap();
    assert!(matches!(out, Some(JsonRpcMessage::Response(r)) if !r.is_error()));
    for tick in 0..8 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            terminator.owns(&session, None).await.unwrap(),
            "the session expired {}ms in, though its owner checked in every 100ms",
            (tick + 1) * 100
        );
    }
}

/// A server whose `on_initialize` takes longer than its call timeout.
#[derive(Clone)]
struct SlowHandshake;

impl McpServerCore for SlowHandshake {
    fn server_info(&self) -> Implementation {
        Implementation::new("slow-handshake", "1.0.0")
    }

    async fn on_initialize(&self, _ctx: &turbomcp_server::InitializeContext) -> McpResult<()> {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok(())
    }
}

/// A handshake answered by `call_timeout` (or abandoned by its client) went
/// on to create its session anyway, once `on_initialize` returned. No client
/// knows that session's id, and it held a place in its owner's quota until
/// it idled out, so a client that kept retrying could fill the quota.
#[tokio::test]
async fn a_handshake_answered_by_the_call_timeout_leaves_no_session() {
    use turbomcp_service::SessionTerminator as _;
    let dispatcher = SlowHandshake
        .into_server()
        .with_call_timeout(Duration::from_millis(50))
        .build();
    let terminator = dispatcher.session_terminator();
    let session = SessionId::new("never-told");
    let mut svc = dispatcher.clone();
    let out = tower::ServiceExt::ready(&mut svc)
        .await
        .unwrap()
        .call(McpRequest::new(initialize()).with(session.clone()))
        .await
        .unwrap();
    assert!(
        matches!(&out, Some(JsonRpcMessage::Response(r)) if r.is_error()),
        "the call timeout answers the handshake: {out:?}"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !terminator.owns(&session, None).await.unwrap(),
        "a session its client was never told about"
    );
}

/// The dispatcher marks a `tools/call`'s target found once it has the tool
/// (and the caller may see it), so telemetry can tell a failed call of a
/// real tool from a name nobody resolved; an unknown name stays unmarked.
#[tokio::test]
async fn a_found_tool_is_marked_for_telemetry() {
    use turbomcp_service::spi::TargetFound;
    let dispatcher = Echo.into_server().build();
    for (name, expected) in [("echo", true), ("nowhere", false)] {
        let found = TargetFound::default();
        let mut svc = dispatcher.clone();
        let call = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": name,
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            })),
        );
        let _ = tower::ServiceExt::ready(&mut svc)
            .await
            .unwrap()
            .call(McpRequest::new(JsonRpcMessage::from(call)).with(found.clone()))
            .await
            .unwrap();
        assert_eq!(found.is_set(), expected, "{name}");
    }
}

/// A tool that runs on through its cancellation.
#[derive(Clone)]
struct Lingerer(Arc<AtomicUsize>);

impl McpServerCore for Lingerer {
    fn server_info(&self) -> Implementation {
        Implementation::new("lingerer", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for Lingerer {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "linger",
            json!({"type": "object", "properties": {}}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        self.0.fetch_sub(1, Ordering::SeqCst);
        Ok(neutral::CallToolResult::text("lingered"))
    }
}

/// A connection served with `await_handlers` (as the WebSocket route is)
/// returns only once its calls have ended, but its session ends with the
/// connection, its tasks and routes with it: waiting on the calls used to
/// keep the session alive too, for as long as a call ran on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_its_calls_doesnt_keep_a_closed_connections_session() {
    #[derive(Default)]
    struct Removals {
        inner: SessionStore,
        removed: AtomicUsize,
    }

    #[async_trait]
    impl SessionBackend for Removals {
        async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
            SessionBackend::insert(&self.inner, id, state).await
        }
        async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
            SessionBackend::get(&self.inner, id).await
        }
        async fn update(
            &self,
            id: &SessionId,
            change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
        ) -> Result<bool, SessionError> {
            SessionBackend::update(&self.inner, id, change).await
        }
        async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
            self.removed.fetch_add(1, Ordering::SeqCst);
            SessionBackend::remove(&self.inner, id).await
        }
        async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError> {
            SessionBackend::sweep_expired(&self.inner).await
        }
    }

    // Ended by the client going away, and by the server shutting down.
    for eof in [true, false] {
        let running = Arc::new(AtomicUsize::new(0));
        let sessions = Arc::new(Removals::default());
        let shutdown = CancellationToken::new();
        let (transport, in_tx, mut out_rx) = pipe();
        let pipe = Pipe::new(transport).with_config(
            ServeConfig::new()
                .with_await_handlers(true)
                .with_eof_grace(Duration::from_millis(50))
                .with_drain_timeout(Duration::from_millis(100))
                .with_shutdown(shutdown.clone()),
        );
        let serving = tokio::spawn(
            Lingerer(Arc::clone(&running))
                .into_server()
                .with_session_backend(Arc::clone(&sessions) as Arc<dyn SessionBackend>)
                .serve(pipe),
        );
        in_tx.send(initialize()).await.unwrap();
        assert!(matches!(next(&mut out_rx).await, JsonRpcMessage::Response(r) if !r.is_error()));
        in_tx
            .send(JsonRpcNotification::new("notifications/initialized", None).into())
            .await
            .unwrap();
        in_tx
            .send(
                JsonRpcRequest::new(
                    1,
                    "tools/call",
                    Some(json!({ "name": "linger", "arguments": {} })),
                )
                .into(),
            )
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while running.load(Ordering::SeqCst) == 0 {
            assert!(tokio::time::Instant::now() < deadline, "the call never ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        if eof {
            drop(in_tx);
        } else {
            shutdown.cancel();
        }
        // Past the drain, well short of the call's end.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            running.load(Ordering::SeqCst),
            1,
            "eof={eof}: the call runs on"
        );
        assert!(
            !serving.is_finished(),
            "eof={eof}: serving waits for the call"
        );
        assert_eq!(
            sessions.removed.load(Ordering::SeqCst),
            1,
            "eof={eof}: the session ended with its connection"
        );
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("serving returns once the call ends")
            .unwrap()
            .unwrap();
        assert_eq!(running.load(Ordering::SeqCst), 0);
    }
}
