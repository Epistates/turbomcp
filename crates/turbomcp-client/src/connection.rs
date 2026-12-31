//! The client connection actor and the [`Connection`] handle.
//!
//! ## Concurrency model — the inverted serve driver
//!
//! A client is the mirror image of the server's `serve` driver
//! (`turbomcp_service::serve_with`): one task owns the [`Transport`], and a
//! single [`tokio::select!`] loop multiplexes the two directions over the one
//! `&mut self` channel. The borrows never overlap because only *one* transport
//! future is ever a selected branch:
//!
//! - **Outbound:** the [`Connection`] handle pushes frames (requests,
//!   notifications, replies to server→client requests) onto an `mpsc`; the
//!   loop's `outbound.recv()` arm hands each to `transport.send()` — `send` runs
//!   in the arm *body*, after a non-transport future fired, so it doesn't hold a
//!   borrow across the select.
//! - **Inbound:** `transport.recv()` *is* a selected future. A `Response` is
//!   matched to its waiting request via the [`Pending`] table; a `Notification`
//!   invalidates whatever it obsoletes in the [`ResponseCache`] and then reaches
//!   the registered [`NotificationHandler`]; a server→client `Request` goes to
//!   whichever handler serves that method (elicit/sample/roots) on a spawned
//!   task whose reply is sent back through a [`WeakSender`](mpsc::WeakSender)
//!   — or, with none registered for it, answered `-32601` inline.
//!
//! A request that is abandoned rather than answered — the timeout in
//! [`Connection::request`] firing, or its caller dropping the future — leaves
//! the `Pending` table *and* the server's queue: see [`AbandonGuard`].
//!
//! The actor holds **no strong** outbound `Sender` (only a [`WeakSender`] for
//! replies), so when every [`Connection`] handle drops, the channel closes, the
//! `outbound.recv()` arm yields `None`, and the loop exits — closing the
//! transport and failing any still-waiting requests with [`ClientError::Closed`].

use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};
use turbomcp_core::{
    Extensions, InvalidFrame, JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, ProtocolVersion, RequestId, meta,
};
use turbomcp_protocol::methods::{notification, request};
use turbomcp_service::Transport;

use crate::cache::ResponseCache;
use crate::error::{ClientError, ClientResult};
use crate::handler::{
    ClientHandlers, HandlerContext, InboundStreamOrigin, dispatch_server_request,
};
use crate::input::{Answerer, InputRoutes, RouteKey};
use crate::progress::ProgressRoutes;
use crate::subscription::SubscriptionRoutes;

/// Default per-request timeout — a request with no answer in this window fails
/// with [`ClientError::Timeout`] rather than hanging forever.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Requests with timeouts at or above this threshold (and without progress-reset
/// or task-augmentation) share the actor's coarse deadline sweep instead of
/// registering a per-call timer on Tokio's timer wheel.
const COARSE_TIMEOUT_THRESHOLD: Duration = Duration::from_secs(1);

/// Tick cadence of the actor's coarse deadline sweep while requests are in flight.
const COARSE_SWEEP_INTERVAL: Duration = Duration::from_millis(250);

/// Maximum number of ready outbound frames drained per `tokio::select!` wake
/// in [`actor`].
const OUTBOUND_BATCH: usize = 8;

/// Boxed future returned by [`DirectRequest::try_send_direct`].
pub type DirectRequestFuture<'a> =
    Pin<Box<dyn Future<Output = ClientResult<(JsonRpcResponse, Extensions)>> + Send + 'a>>;

/// Transport capability for executing independent JSON-RPC requests directly
/// on the caller's task, bypassing [`Connection`]'s single actor loop (for
/// example, concurrent Streamable HTTP `POST`s).
///
/// The connection actor continues driving [`Transport::recv_with`] for
/// standalone SSE `GET` streams, notifications, and server→client requests,
/// and [`Transport::send_with`] for notifications, replies, and any request
/// for which [`try_send_direct`](Self::try_send_direct) returns `None`.
pub trait DirectRequest: Send + Sync + 'static {
    /// Whether this transport currently handles direct requests.
    fn supports_direct_requests(&self) -> bool {
        false
    }

    /// Execute `request` directly on the caller's task if supported, or return
    /// `None` to route it through [`Connection`]'s actor loop.
    ///
    /// Returning `None` avoids boxing and preserves actor-mediated ordering
    /// (for example, `subscriptions/listen` or requests that need actor-owned
    /// state). Dropping the returned future must cancel the in-flight request.
    fn try_send_direct<'a>(
        &'a self,
        request: &'a JsonRpcRequest,
        facts: &'a Extensions,
    ) -> Option<DirectRequestFuture<'a>> {
        let _ = (request, facts);
        None
    }
}

/// Extension of [`Transport`] for client transports that can optionally
/// execute concurrent requests directly on the caller's task.
///
/// Any [`Transport`] works with [`Connection::new`] /
/// [`ClientBuilder::connect`](crate::ClientBuilder::connect). A transport that
/// also implements `ClientTransport` can be connected with
/// [`Connection::connect_direct`] or
/// [`ClientBuilder::connect_direct`](crate::ClientBuilder::connect_direct) so
/// concurrent request/response calls bypass the single actor task while
/// keeping inbound SSE, notification, and server-request routing intact.
pub trait ClientTransport: Transport {
    /// Optional direct-request executor. Defaults to `None` (all traffic goes
    /// through the connection actor).
    fn direct_requester(&self) -> Option<Arc<dyn DirectRequest>> {
        None
    }
}

/// One in-flight request waiting in [`PendingTable`].
struct PendingEntry {
    reply: oneshot::Sender<Result<Value, ClientError>>,
    /// Set when the actor's coarse 250ms sweep enforces this request's
    /// deadline instead of a per-call `sleep_until`.
    deadline: Option<tokio::time::Instant>,
    /// Original timeout duration, used to restore the full timeout after an
    /// inbound server-request pause finishes.
    timeout: Option<Duration>,
    /// When the current inbound-request pause began (capped at `input_timeout`).
    paused_since: Option<tokio::time::Instant>,
}

/// The waiting side of in-flight requests, paired with a lock-free count of
/// entries managed by the actor's coarse deadline sweep.
#[derive(Default)]
struct PendingTable {
    map: Mutex<HashMap<RequestId, PendingEntry>>,
    coarse: AtomicUsize,
}

impl PendingTable {
    fn insert(&self, id: RequestId, entry: PendingEntry) {
        let is_coarse = entry.deadline.is_some();
        let replaced = self.map.lock().insert(id, entry);
        let was_coarse = replaced.is_some_and(|old| old.deadline.is_some());
        match (was_coarse, is_coarse) {
            (false, true) => {
                self.coarse.fetch_add(1, Ordering::Release);
            }
            (true, false) => {
                self.coarse.fetch_sub(1, Ordering::Release);
            }
            _ => {}
        }
    }

    fn remove(&self, id: &RequestId) -> Option<PendingEntry> {
        let removed = self.map.lock().remove(id);
        if removed.as_ref().is_some_and(|e| e.deadline.is_some()) {
            self.coarse.fetch_sub(1, Ordering::Release);
        }
        removed
    }

    fn take_all(&self) -> HashMap<RequestId, PendingEntry> {
        let taken = std::mem::take(&mut *self.map.lock());
        self.coarse.store(0, Ordering::Release);
        taken
    }

    fn clear(&self) {
        self.map.lock().clear();
        self.coarse.store(0, Ordering::Release);
    }

    fn len(&self) -> usize {
        self.map.lock().len()
    }

    fn has_coarse(&self) -> bool {
        self.coarse.load(Ordering::Acquire) > 0
    }

    fn only_key(&self) -> Option<RequestId> {
        let map = self.map.lock();
        (map.len() == 1)
            .then(|| map.keys().next().cloned())
            .flatten()
    }

    /// Expire coarse-managed entries whose deadline has passed, honoring
    /// active inbound server-request pauses (up to `input_timeout`).
    fn sweep_expired(&self, inflight: &HashMap<RequestId, Inflight>, input_timeout: Duration) {
        let now = tokio::time::Instant::now();
        let unattributed = inflight.values().any(|i| i.related.is_none());
        let mut expired_ids = Vec::new();
        let mut expired_senders = Vec::new();
        {
            let mut map = self.map.lock();
            for (id, entry) in map.iter_mut() {
                let Some(deadline) = entry.deadline else {
                    continue;
                };
                let paused =
                    unattributed || inflight.values().any(|i| i.related.as_ref() == Some(id));
                if paused {
                    let since = *entry.paused_since.get_or_insert(now);
                    if now.saturating_duration_since(since) < input_timeout {
                        if let Some(timeout) = entry.timeout {
                            entry.deadline = Some(now + timeout);
                        }
                        continue;
                    }
                } else {
                    entry.paused_since = None;
                }
                if now >= deadline {
                    expired_ids.push(id.clone());
                }
            }
            for id in &expired_ids {
                if let Some(entry) = map.remove(id) {
                    if entry.deadline.is_some() {
                        self.coarse.fetch_sub(1, Ordering::Release);
                    }
                    expired_senders.push(entry.reply);
                }
            }
        }
        for sender in expired_senders {
            let _ = sender.send(Err(ClientError::Timeout));
        }
    }
}

/// Where one request's answer arrives.
type Reply = oneshot::Receiver<Result<Value, ClientError>>;

/// One outbound frame and the facts meant for the transport alone (the
/// revision it goes out under, `Mcp-Param-*` mirrors).
struct Frame {
    msg: JsonRpcMessage,
    facts: Extensions,
    /// The observer's scope for a notification, finished once it is written.
    sent: Option<Sent>,
}

impl Frame {
    fn new(msg: JsonRpcMessage, facts: Extensions) -> Self {
        Self {
            msg,
            facts,
            sent: None,
        }
    }
}

/// An outgoing notification the observer watches: it ends when the
/// transport has written it, or as [`ClientError::Closed`] if the frame is
/// dropped unwritten.
struct Sent(Option<Box<dyn crate::RequestScope>>);

impl Sent {
    fn written(mut self, outcome: Result<(), ClientError>) {
        if let Some(scope) = self.0.take() {
            match outcome {
                Ok(()) => scope.finish(Ok(&Value::Null)),
                Err(error) => scope.finish(Err(&error)),
            }
        }
    }
}

impl Drop for Sent {
    fn drop(&mut self) {
        if let Some(scope) = self.0.take() {
            scope.finish(Err(&ClientError::Closed));
        }
    }
}

/// Shared connection state, held by every [`Connection`] clone.
struct Inner {
    /// Per-call input handlers (shared with the actor).
    input: Arc<InputRoutes>,
    /// Frames the client wants to send (the actor owns the receiver). The actor
    /// holds only a `WeakSender`, so dropping all handles closes the channel.
    outbound: mpsc::Sender<Frame>,
    /// The runtime the actor runs on, where a cancellation that finds
    /// `outbound` full waits for room (see [`Connection::cancel_on_wire`]).
    runtime: tokio::runtime::Handle,
    /// In-flight requests awaiting a response (shared with the actor).
    pending: Arc<PendingTable>,
    /// Optional direct-request executor bypassing the single actor loop for
    /// concurrent request/response calls (e.g., Streamable HTTP POSTs).
    direct: Option<Arc<dyn DirectRequest>>,
    /// Monotonic request-id source (process-local; integer ids).
    next_id: AtomicI64,
    /// How long [`Connection::request`] waits before giving up.
    request_timeout: Duration,
    /// The revision this session settled on, shared with the actor.
    ///
    /// The actor starts before the handshake does, so this is written once the
    /// negotiation resolves. It decides how a *reply* to a server→client
    /// request is shaped, which differs by revision — `2025-06-18` sampling
    /// results carry one content block, not a list.
    negotiated: Arc<Mutex<ProtocolVersion>>,
    shutdown: tokio_util::sync::CancellationToken,
    done: tokio_util::sync::CancellationToken,
    admission: tokio::sync::Semaphore,
    /// Whether the transport is Streamable HTTP, where header-level features
    /// (`x-mcp-header` mirrors, `MCP-Protocol-Version`) apply.
    carries_headers: bool,
    /// Where each call's `notifications/progress` goes (shared with the actor).
    progress: Arc<ProgressRoutes>,
    /// Live `subscriptions/listen` streams (shared with the actor).
    subscriptions: Arc<SubscriptionRoutes>,
    /// The server→client requests this client is answering right now, by
    /// the request of ours they belong to. A request's timeout stops while
    /// its own are being answered (the client, not the server, is the one
    /// taking its time), for at most `input_timeout` at a time.
    inbound: watch::Receiver<Answering>,
    /// The longest one request's timeout stays stopped for input.
    input_timeout: Duration,
    /// Bumped on each `notifications/tools/list_changed` (shared with the
    /// actor), so what the client learned from `tools/list` can tell it is
    /// out of date.
    tools_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Watches every request this connection sends.
    observer: Option<Arc<dyn crate::RequestObserver>>,
    /// The connection the transport carries, for the observer.
    network: Option<turbomcp_service::NetworkFacts>,
    /// When the connection opened, for the observer's session duration.
    opened: Instant,
    /// Whether a handshake settled `negotiated` (it starts as a default),
    /// shared with the actor.
    settled: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(observer) = &self.observer {
            let version = self.negotiated.lock().clone();
            observer.closed(&crate::observe::ClosedSession {
                duration: self.opened.elapsed(),
                protocol_version: self.settled.load(Ordering::Acquire).then_some(&version),
                network: self.network.as_ref(),
            });
        }
    }
}

/// A raw connection to a live MCP peer — the transport + request/response
/// correlation, with no protocol knowledge.
///
/// Cheaply [`Clone`]able (all clones share one connection); dropping the last
/// clone closes the connection. The [`request`](Self::request) /
/// [`notify`](Self::notify) methods speak raw JSON-RPC. The typed, negotiated
/// MCP API (`initialize`, `list_tools`, …) is [`Client`](crate::Client), which
/// wraps a `Connection` and stamps the right version metadata.
#[derive(Clone)]
pub struct Connection {
    inner: Arc<Inner>,
}

impl core::fmt::Debug for Connection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Connection")
            .field("request_timeout", &self.inner.request_timeout)
            .field("closed", &self.inner.outbound.is_closed())
            .field("in_flight", &self.inner.pending.len())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Spawn the connection actor over `transport` with the default timeout and
    /// no client-serving handler.
    pub fn new<T>(transport: T) -> Self
    where
        T: Transport,
    {
        Self::connect(transport, DEFAULT_REQUEST_TIMEOUT)
    }

    /// Spawn the connection actor with an explicit per-request timeout and no
    /// client-serving handler.
    pub fn with_timeout<T>(transport: T, request_timeout: Duration) -> Self
    where
        T: Transport,
    {
        Self::connect(transport, request_timeout)
    }

    /// Spawn the connection actor with an explicit per-request timeout and no
    /// client-serving handler. The typed [`Client`](crate::Client) installs
    /// handlers through its builder.
    pub fn connect<T>(transport: T, request_timeout: Duration) -> Self
    where
        T: Transport,
    {
        Self::connect_with_cache(
            transport,
            (request_timeout, DEFAULT_INPUT_TIMEOUT),
            ClientHandlers::default(),
            None,
            None,
            None,
        )
    }

    /// Spawn the connection over a [`ClientTransport`], enabling its
    /// [`DirectRequest`] fast path if provided.
    pub fn connect_direct<T>(transport: T, request_timeout: Duration) -> Self
    where
        T: ClientTransport,
    {
        let direct = transport.direct_requester();
        Self::connect_with_cache(
            transport,
            (request_timeout, DEFAULT_INPUT_TIMEOUT),
            ClientHandlers::default(),
            None,
            None,
            direct,
        )
    }

    /// Spawn the connection over `transport` with an explicit [`DirectRequest`]
    /// executor bypassing the actor loop for concurrent RPCs.
    pub fn connect_with_direct<T>(
        transport: T,
        request_timeout: Duration,
        direct: Arc<dyn DirectRequest>,
    ) -> Self
    where
        T: Transport,
    {
        Self::connect_with_cache(
            transport,
            (request_timeout, DEFAULT_INPUT_TIMEOUT),
            ClientHandlers::default(),
            None,
            None,
            Some(direct),
        )
    }

    /// [`connect`](Self::connect), plus a [`ResponseCache`] the actor
    /// invalidates on inbound `*_list_changed` / `resources/updated`
    /// notifications (the [`Client`](crate::Client) wires this).
    pub(crate) fn connect_with_cache<T>(
        transport: T,
        (request_timeout, input_timeout): (Duration, Duration),
        handler: ClientHandlers,
        cache: Option<Arc<ResponseCache>>,
        observer: Option<Arc<dyn crate::RequestObserver>>,
        direct: Option<Arc<dyn DirectRequest>>,
    ) -> Self
    where
        T: Transport,
    {
        // Capacity mirrors the server driver's default outbound buffer.
        let (tx, rx) = mpsc::channel::<Frame>(1024);
        let pending: Arc<PendingTable> = Arc::new(PendingTable::default());
        let weak_out = tx.downgrade();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let done = tokio_util::sync::CancellationToken::new();
        let negotiated = Arc::new(Mutex::new(ProtocolVersion::LATEST));
        let caps = transport.capabilities();
        let carries_headers = caps.streamable_http;
        let network = caps.network;
        let progress = Arc::new(ProgressRoutes::default());
        let subscriptions = Arc::new(SubscriptionRoutes::default());
        let (inbound_tx, inbound) = watch::channel(Answering::default());
        let input = Arc::new(InputRoutes::default());
        let tools_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let settled = Arc::new(AtomicBool::new(false));
        tokio::spawn(actor(
            transport,
            rx,
            SessionState {
                pending: Arc::clone(&pending),
                handler,
                weak_out,
                cache,
                negotiated: Arc::clone(&negotiated),
                progress: Arc::clone(&progress),
                subscriptions: Arc::clone(&subscriptions),
                inbound: inbound_tx,
                input: Arc::clone(&input),
                tools_generation: Arc::clone(&tools_generation),
                input_timeout,
                observer: observer.clone(),
                network: network.clone(),
                settled: Arc::clone(&settled),
            },
            (shutdown.clone(), done.clone()),
        ));
        Self {
            inner: Arc::new(Inner {
                outbound: tx,
                runtime: tokio::runtime::Handle::current(),
                pending,
                direct,
                next_id: AtomicI64::new(1),
                request_timeout,
                input_timeout,
                tools_generation,
                negotiated,
                shutdown,
                done,
                admission: tokio::sync::Semaphore::new(1024),
                carries_headers,
                progress,
                subscriptions,
                inbound,
                input,
                observer,
                network,
                opened: Instant::now(),
                settled,
            }),
        }
    }

    /// Route the input requests of task `task_id` to `handlers` until the
    /// guard drops.
    pub(crate) fn route_task_input(
        &self,
        task_id: &str,
        handlers: ClientHandlers,
    ) -> crate::input::InputGuard {
        self.inner
            .input
            .register(RouteKey::Task(task_id.to_owned()), handlers)
    }

    /// How many times the server has said its tool list changed.
    pub(crate) fn tools_generation(&self) -> u64 {
        self.inner.tools_generation.load(Ordering::Acquire)
    }

    /// The configured timeout for answering server→client input requests.
    pub(crate) fn input_timeout(&self) -> Duration {
        self.inner.input_timeout
    }

    /// Record the revision the handshake settled on, so replies to
    /// server→client requests are shaped for it.
    pub(crate) fn set_negotiated_version(&self, version: ProtocolVersion) {
        *self.inner.negotiated.lock() = version;
        self.inner.settled.store(true, Ordering::Release);
    }

    /// Whether this connection runs over Streamable HTTP, which is where the
    /// spec's HTTP-only rules (`x-mcp-header` mirroring) apply.
    pub(crate) fn carries_headers(&self) -> bool {
        self.inner.carries_headers
    }

    /// Whether the connection has ended: the server went away, or it was
    /// closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.done.is_cancelled()
    }

    /// Resolves once the connection has ended.
    pub async fn closed(&self) {
        self.inner.done.cancelled().await;
    }

    /// Cancel this connection and wait for its owned tasks and transport to
    /// close. Applies to all clones; transport cleanup is bounded to five seconds.
    pub async fn close(&self) {
        self.inner.shutdown.cancel();
        self.inner.done.cancelled().await;
    }

    /// Issue a request and await its result.
    ///
    /// # Errors
    /// [`ClientError::Rpc`] if the server returns an error object,
    /// [`ClientError::Timeout`] if no answer arrives in time, or
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn request(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> ClientResult<Value> {
        self.request_with(method, params, Extensions::new()).await
    }

    /// [`request`](Self::request), with facts for the transport: the
    /// revision the request goes out under
    /// ([`WireVersion`](turbomcp_service::WireVersion)) and any `Mcp-Param-*`
    /// mirrors ([`ParamHeaders`](turbomcp_service::ParamHeaders)).
    ///
    /// # Errors
    /// As [`request`](Self::request).
    pub async fn request_with(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        facts: Extensions,
    ) -> ClientResult<Value> {
        self.request_waiting(method, params, facts, Wait::default())
            .await
    }

    /// Per-call progress routes, for a caller that mints a token.
    pub(crate) fn progress_routes(&self) -> &Arc<ProgressRoutes> {
        &self.inner.progress
    }

    /// Live subscription routes.
    pub(crate) fn subscriptions(&self) -> &Arc<SubscriptionRoutes> {
        &self.inner.subscriptions
    }

    /// A fresh request id, for a caller that has to know it before the
    /// request goes out (a subscription, whose id this is).
    pub(crate) fn mint_id(&self) -> RequestId {
        RequestId::Number(self.inner.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// [`request_with`](Self::request_with), waiting as `wait` says.
    ///
    /// The clock stops while this client is answering a server→client request
    /// (a legacy `tools/call` whose server asked the user something): the
    /// protocol can't say which call such a request belongs to, and timing out
    /// the call while its user types the answer threw the answer away.
    pub(crate) async fn request_waiting(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        facts: Extensions,
        wait: Wait,
    ) -> ClientResult<Value> {
        self.request_as(self.mint_id(), method, params, facts, wait)
            .await
    }

    /// [`request_waiting`](Self::request_waiting) under an id from
    /// [`mint_id`](Self::mint_id), shown to the observer if there is one.
    pub(crate) async fn request_as(
        &self,
        id: RequestId,
        method: impl Into<String>,
        params: Option<Value>,
        facts: Extensions,
        wait: Wait,
    ) -> ClientResult<Value> {
        let method = method.into();
        let Some(observer) = self.inner.observer.clone() else {
            return self.request_as_inner(id, method, params, facts, wait).await;
        };
        let mut params = params;
        let scope = observer.start(
            &crate::OutboundRequest::new(
                Some(&id),
                &method,
                params.as_ref().and_then(Value::as_object),
            )
            .with_protocol_version(facts.get::<turbomcp_service::WireVersion>().map(|w| &w.0))
            .with_network(self.inner.network.as_ref()),
        );
        turbomcp_service::spi::merge_meta(&mut params, scope.meta());
        let result = self.request_as_inner(id, method, params, facts, wait).await;
        scope.finish(result.as_ref());
        result
    }

    async fn request_as_inner(
        &self,
        id: RequestId,
        method: String,
        params: Option<Value>,
        facts: Extensions,
        wait: Wait,
    ) -> ClientResult<Value> {
        let timeout = if wait.no_timeout {
            None
        } else {
            Some(wait.timeout.unwrap_or(self.inner.request_timeout))
        };
        let mut deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);
        // Fast path: skip Tokio timer-wheel registration when uncontended.
        let _admission = match self.inner.admission.try_acquire() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                within(deadline, self.inner.admission.acquire())
                    .await
                    .ok_or(ClientError::Timeout)?
                    .map_err(|_| ClientError::Closed)?
            }
            Err(tokio::sync::TryAcquireError::Closed) => return Err(ClientError::Closed),
        };
        // Routed before the request goes out: its server requests may arrive
        // before anything else does.
        let _input = wait.input.clone().map(|handlers| {
            self.inner
                .input
                .register(RouteKey::Request(id.clone()), handlers)
        });
        let is_task_augmented = task_augmented(params.as_ref());
        let has_progress = wait.progress.is_some() || has_progress_token(params.as_ref());
        let notify_on_abandon = cancellable(&method, params.as_ref());
        let request = JsonRpcRequest::new(id.clone(), method, params);

        // Direct-request fast path (e.g., concurrent Streamable HTTP POSTs):
        // runs on the caller's task, bypassing the single actor loop while
        // preserving admission, observer, input routes, timeouts, cancellation,
        // and background SSE/notification handling on the actor. Progress-bearing
        // requests stay on the actor path so `notifications/progress` frames
        // queued ahead of the response are delivered strictly before the call
        // returns and drops its progress route.
        if !is_task_augmented
            && !has_progress
            && let Some(direct) = &self.inner.direct
            && direct.supports_direct_requests()
            && let Some(direct_fut) = direct.try_send_direct(&request, &facts)
        {
            return self
                .await_direct_request(
                    id,
                    direct_fut,
                    deadline,
                    timeout,
                    wait.progress,
                    notify_on_abandon,
                )
                .await;
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        // Default/long timeouts (>= 1s) without progress reset or task
        // augmentation share the actor's coarse 250ms deadline sweep,
        // avoiding per-call Tokio timer-wheel insert/cancel contention.
        let use_coarse = timeout.is_some_and(|t| t >= COARSE_TIMEOUT_THRESHOLD)
            && wait.progress.is_none()
            && !is_task_augmented;
        self.inner.pending.insert(
            id.clone(),
            PendingEntry {
                reply: reply_tx,
                deadline: use_coarse.then_some(deadline).flatten(),
                timeout: use_coarse.then_some(timeout).flatten(),
                paused_since: None,
            },
        );

        // The same deadline covers admission and the response. Register cleanup
        // before the first await, including a caller dropping an unsent request.
        let mut abandon = AbandonGuard {
            conn: self,
            id: id.clone(),
            reason: Some("the caller dropped the request"),
            notify: false,
            sent: false,
            registered_pending: true,
            reply: Some(reply_rx),
            task_augmented: is_task_augmented,
        };
        let frame = Frame::new(JsonRpcMessage::Request(request), facts);
        // Fast path: skip Tokio timer-wheel registration when the queue has room.
        let sent = match self.inner.outbound.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(frame)) => {
                within(deadline, self.inner.outbound.send(frame))
                    .await
                    .ok_or(ClientError::Timeout)?
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(ClientError::Closed),
        };
        match sent {
            Ok(()) => {
                abandon.sent = true;
                abandon.notify = notify_on_abandon;
            }
            Err(_) => return Err(ClientError::Closed),
        }

        let reply = |r: Result<ClientResult<Value>, oneshot::error::RecvError>| match r {
            Ok(result) => result,
            // The actor dropped the sender (connection closed) before replying.
            Err(_recv) => Err(ClientError::Closed),
        };
        let reply_rx = abandon.reply.as_mut().expect("held until the guard drops");
        let mut ticks = wait.progress;
        let outcome = if use_coarse {
            let outcome = reply((&mut *reply_rx).await);
            if matches!(&outcome, Err(ClientError::Timeout)) {
                abandon.reason = Some("the client's request timeout elapsed");
                return outcome;
            }
            outcome
        } else if deadline.is_none() && ticks.is_none() {
            reply((&mut *reply_rx).await)
        } else {
            loop {
                tokio::select! {
                    r = &mut *reply_rx => break reply(r),
                    () = sleep_until(deadline) => {
                        // Only a timed-out call needs a receiver of its own.
                        let mut inbound = self.inner.inbound.clone();
                        if inbound.borrow().pauses(&id) {
                            // Paused: wait for the client to finish answering this
                            // request's questions (for so long at most), then give
                            // the request its full timeout again.
                            let cap = self.inner.input_timeout;
                            tokio::select! {
                                r = &mut *reply_rx => break reply(r),
                                answered = tokio::time::timeout(cap, inbound.wait_for(|a| !a.pauses(&id))) => {
                                    match answered {
                                        Ok(Ok(_)) => {
                                            if let Some(timeout) = timeout {
                                                deadline = Some(tokio::time::Instant::now() + timeout);
                                            }
                                            continue;
                                        }
                                        Ok(Err(_closed)) => break Err(ClientError::Closed),
                                        Err(_elapsed) => {}
                                    }
                                }
                            }
                        }
                        abandon.reason = Some("the client's request timeout elapsed");
                        return Err(ClientError::Timeout);
                    }
                    res = async {
                        match ticks.as_mut() {
                            Some(ticks) => ticks.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match res {
                            Ok(()) => {
                                if let Some(timeout) = timeout {
                                    deadline = Some(tokio::time::Instant::now() + timeout);
                                }
                            }
                            Err(_) => ticks = None,
                        }
                    }
                }
            }
        };
        // Answered: `complete_pending` already took the entry, and there is
        // nothing for the server to stop doing.
        abandon.reason = None;
        outcome
    }

    async fn await_direct_request(
        &self,
        id: RequestId,
        mut direct_fut: DirectRequestFuture<'_>,
        mut deadline: Option<tokio::time::Instant>,
        timeout: Option<Duration>,
        mut ticks: Option<watch::Receiver<()>>,
        notify_on_abandon: bool,
    ) -> ClientResult<Value> {
        if self.inner.done.is_cancelled() {
            return Err(ClientError::Closed);
        }
        let mut abandon = AbandonGuard {
            conn: self,
            id: id.clone(),
            reason: Some("the caller dropped the request"),
            notify: notify_on_abandon,
            sent: true,
            registered_pending: false,
            reply: None,
            task_augmented: false,
        };
        let done = &self.inner.done;
        let result = loop {
            tokio::select! {
                () = done.cancelled() => {
                    abandon.reason = None;
                    return Err(ClientError::Closed);
                }
                res = &mut direct_fut => break res,
                () = sleep_until(deadline), if deadline.is_some() => {
                    let mut inbound = self.inner.inbound.clone();
                    if inbound.borrow().pauses(&id) {
                        let cap = self.inner.input_timeout;
                        tokio::select! {
                            () = done.cancelled() => {
                                abandon.reason = None;
                                return Err(ClientError::Closed);
                            }
                            res = &mut direct_fut => break res,
                            answered = tokio::time::timeout(cap, inbound.wait_for(|a| !a.pauses(&id))) => {
                                match answered {
                                    Ok(Ok(_)) => {
                                        if let Some(timeout) = timeout {
                                            deadline = Some(tokio::time::Instant::now() + timeout);
                                        }
                                        continue;
                                    }
                                    Ok(Err(_closed)) => {
                                        abandon.reason = None;
                                        return Err(ClientError::Closed);
                                    }
                                    Err(_elapsed) => {}
                                }
                            }
                        }
                    }
                    abandon.reason = Some("the client's request timeout elapsed");
                    return Err(ClientError::Timeout);
                }
                res = async {
                    match ticks.as_mut() {
                        Some(ticks) => ticks.changed().await,
                        None => std::future::pending().await,
                    }
                }, if ticks.is_some() => {
                    match res {
                        Ok(()) => {
                            if let Some(timeout) = timeout {
                                deadline = Some(tokio::time::Instant::now() + timeout);
                            }
                        }
                        Err(_) => ticks = None,
                    }
                }
            }
        };
        abandon.reason = None;
        let (resp, resp_facts) = result?;
        if !self.inner.input.is_empty()
            && let Some(task_id) = resp
                .result
                .as_ref()
                .filter(|r| r.get("content").is_none())
                .and_then(|r| r.get("task"))
                .and_then(|t| t.get("taskId"))
                .and_then(Value::as_str)
        {
            self.inner.input.became_task(&id, task_id);
        }
        let failure = resp_facts
            .get::<turbomcp_service::TransportFailure>()
            .cloned();
        response_to_outcome(resp, failure)
    }

    /// Send a fire-and-forget notification (no response is expected).
    ///
    /// # Errors
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn notify(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> ClientResult<()> {
        self.notify_with(method, params, Extensions::new()).await
    }

    /// [`notify`](Self::notify), with facts for the transport (see
    /// [`request_with`](Self::request_with)).
    ///
    /// # Errors
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn notify_with(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        facts: Extensions,
    ) -> ClientResult<()> {
        let msg = JsonRpcMessage::Notification(JsonRpcNotification::new(method, params));
        let frame = self.frame(msg, facts);
        self.inner
            .outbound
            .send(frame)
            .await
            .map_err(|_| ClientError::Closed)
    }

    /// `msg` as a frame, with the observer watching it if it is a
    /// notification (a request is watched where it waits for its response).
    fn frame(&self, mut msg: JsonRpcMessage, facts: Extensions) -> Frame {
        let (Some(observer), JsonRpcMessage::Notification(note)) = (&self.inner.observer, &mut msg)
        else {
            return Frame::new(msg, facts);
        };
        let negotiated = self.inner.negotiated.lock().clone();
        let version = facts
            .get::<turbomcp_service::WireVersion>()
            .map(|w| &w.0)
            .or_else(|| {
                self.inner
                    .settled
                    .load(Ordering::Acquire)
                    .then_some(&negotiated)
            });
        let scope = observer.start(
            &crate::OutboundRequest::new(
                None,
                &note.method,
                note.params.as_ref().and_then(Value::as_object),
            )
            .with_protocol_version(version)
            .with_network(self.inner.network.as_ref()),
        );
        turbomcp_service::spi::merge_meta(&mut note.params, scope.meta());
        Frame {
            msg,
            facts,
            sent: Some(Sent(Some(scope))),
        }
    }

    /// Push a raw frame onto the outbound wire (e.g. a reply to a server→client
    /// request). Ordered with all other outbound frames by the single writer.
    ///
    /// # Errors
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn send_message(&self, msg: JsonRpcMessage) -> ClientResult<()> {
        let frame = self.frame(msg, Extensions::new());
        self.inner
            .outbound
            .send(frame)
            .await
            .map_err(|_| ClientError::Closed)
    }

    /// Drop a pending request that will never complete (timed out, or never
    /// reached the wire).
    fn forget(&self, id: &RequestId) {
        self.inner.pending.remove(id);
    }

    /// Request `id` asked to run as a task and was abandoned before its
    /// answer named the task. `notifications/cancelled` is forbidden for it,
    /// so wait (for up to the request timeout) for the answer, and cancel the
    /// task it names with `tasks/cancel`. Holds the connection only weakly:
    /// a connection dropped meanwhile has no task left to cancel.
    fn cancel_task_when_named(&self, id: RequestId, reply: Reply) {
        let inner = Arc::downgrade(&self.inner);
        let wait = self.inner.request_timeout;
        self.inner.runtime.spawn(async move {
            let answer = tokio::time::timeout(wait, reply).await;
            let Some(inner) = inner.upgrade() else { return };
            let conn = Connection { inner };
            conn.forget(&id);
            let Ok(Ok(Ok(answer))) = answer else { return };
            let Some(task_id) = answer
                .get("task")
                .filter(|_| answer.get("content").is_none())
                .and_then(|task| task.get("taskId"))
                .and_then(Value::as_str)
            else {
                return;
            };
            let version = conn.inner.negotiated.lock().clone();
            let cancelled = conn
                .request_with(
                    request::TASKS_CANCEL,
                    Some(serde_json::json!({ "taskId": task_id })),
                    Extensions::new().with(turbomcp_service::WireVersion(version)),
                )
                .await;
            if let Err(error) = cancelled {
                tracing::debug!(%task_id, %error, "tasks/cancel for an abandoned call's task failed");
            }
        });
    }

    /// Tell the server to stop working on `id` (cancellation spec: receivers
    /// SHOULD stop processing, free resources, and send no response).
    ///
    /// This runs from a `Drop`, which cannot await. `try_send` keeps it in
    /// order behind the request. When the queue is full, a task on the
    /// actor's runtime waits for room with `send`: the channel serves waiting
    /// senders first in, first out, and hands them freed room before any
    /// `try_send` can take it, so the cancellation still goes out after the
    /// request it cancels and steady traffic can't starve it. Closing the
    /// connection here instead failed every other call on it.
    pub(crate) fn cancel_on_wire(&self, id: &RequestId, reason: &str) {
        let params = serde_json::json!({ "requestId": id, "reason": reason });
        let msg = JsonRpcMessage::Notification(JsonRpcNotification::new(
            notification::CANCELLED,
            Some(params),
        ));
        match self
            .inner
            .outbound
            .try_send(self.frame(msg, Extensions::new()))
        {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(frame)) => {
                let outbound = self.inner.outbound.clone();
                self.inner.runtime.spawn(async move {
                    // Closed means the actor is gone, and the request with it.
                    let _ = outbound.send(frame).await;
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!(request_id = ?id, "connection closed; nothing to cancel");
            }
        }
    }
}

/// May a client abandoning `method` say so with `notifications/cancelled`?
///
/// Two requests are carved out by the cancellation spec, and both are MUST NOT
/// rather than a preference.
fn cancellable(method: &str, params: Option<&Value>) -> bool {
    // "The `initialize` request MUST NOT be cancelled by clients." Its draft
    // counterpart is a plain request with no session to unwind, so cancelling
    // it says nothing the disconnect does not.
    if method == request::INITIALIZE || method == request::DISCOVER {
        return false;
    }
    // "For task-augmented requests, the `tasks/cancel` request MUST be used
    // instead of the `notifications/cancelled` notification." The `task` field
    // is what augments the request, so its presence is the test. A draft task
    // is server-initiated and has no such field: until the server hands back a
    // handle there is no task to cancel, and the notification is all we have.
    !task_augmented(params)
}

/// Whether a request asks to run as a task (`2025-11-25`): its `task` field.
fn task_augmented(params: Option<&Value>) -> bool {
    params.is_some_and(|p| p.get("task").is_some())
}

fn has_progress_token(params: Option<&Value>) -> bool {
    params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(turbomcp_core::meta::keys::PROGRESS_TOKEN))
        .is_some_and(|v| !v.is_null())
}

/// Retracts an abandoned request unless disarmed, covering both ways a caller
/// stops waiting: our own request timeout, and the future being dropped
/// mid-flight. Either way the entry has to leave `pending` (or a long-lived
/// client leaks one per abandoned call) and the server has to be told, or it
/// keeps working on an answer no one will read.
struct AbandonGuard<'a> {
    conn: &'a Connection,
    id: RequestId,
    /// Why the request was abandoned; `None` once it resolved, which disarms.
    reason: Option<&'static str>,
    /// Cleared for the requests [`cancellable`] rules out. The pending entry is
    /// still retracted; only the notification is withheld.
    notify: bool,
    /// Whether the request actually reached the outbound queue.
    sent: bool,
    /// Whether an entry was inserted in `conn.inner.pending`.
    registered_pending: bool,
    /// Where the answer arrives, held here so an abandoned task-augmented
    /// request can still learn which task to cancel.
    reply: Option<Reply>,
    /// Whether the request asked to run as a task.
    task_augmented: bool,
}

impl Drop for AbandonGuard<'_> {
    fn drop(&mut self) {
        let Some(reason) = self.reason else { return };
        if self.task_augmented
            && self.sent
            && let Some(reply) = self.reply.take()
        {
            self.conn.cancel_task_when_named(self.id.clone(), reply);
            return;
        }
        if self.registered_pending {
            self.conn.forget(&self.id);
        }
        if self.notify {
            self.conn.cancel_on_wire(&self.id, reason);
        }
    }
}

/// How long one request waits, when it isn't the connection's default.
#[derive(Clone, Debug, Default)]
pub(crate) struct Wait {
    /// Instead of the connection's request timeout.
    pub(crate) timeout: Option<Duration>,
    /// Ignore the connection's request timeout entirely (long-lived streams).
    pub(crate) no_timeout: bool,
    /// Ticks on each progress update; each restarts the timeout.
    pub(crate) progress: Option<watch::Receiver<()>>,
    /// Who answers the server requests that belong to this one.
    pub(crate) input: Option<ClientHandlers>,
}

/// Await `future` until `deadline`, or forever when there is no deadline.
async fn within<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future).await.ok(),
        None => Some(future.await),
    }
}

/// Sleep until `deadline`, or forever when there is no deadline.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The connection actor: owns the transport, multiplexes both directions.
/// Everything the actor and its inbound router need beyond the transport
/// itself: what a frame might complete, who answers it, and how to reply.
struct SessionState {
    /// In-flight requests awaiting a response.
    pending: Arc<PendingTable>,
    /// How this client answers server→client requests.
    handler: ClientHandlers,
    /// Where a spawned handler task writes its reply. Weak so that dropping
    /// every `Connection` still closes the channel.
    weak_out: mpsc::WeakSender<Frame>,
    /// The SEP-2549 response cache, invalidated on inbound notifications.
    cache: Option<Arc<ResponseCache>>,
    /// The revision the handshake settled on: written once, read per inbound
    /// server→client request to shape the reply.
    negotiated: Arc<Mutex<ProtocolVersion>>,
    /// Per-call progress routes.
    progress: Arc<ProgressRoutes>,
    /// Live subscriptions.
    subscriptions: Arc<SubscriptionRoutes>,
    /// Published count of server→client requests in their handlers.
    inbound: watch::Sender<Answering>,
    /// Per-call input handlers.
    input: Arc<InputRoutes>,
    /// See `Inner::tools_generation`.
    tools_generation: Arc<std::sync::atomic::AtomicU64>,
    /// The longest a handler may take to answer one server→client request.
    input_timeout: Duration,
    /// Watches every request and notification the server sends.
    observer: Option<Arc<dyn crate::RequestObserver>>,
    /// The connection the transport carries, for the observer.
    network: Option<turbomcp_service::NetworkFacts>,
    /// Whether a handshake settled `negotiated`.
    settled: Arc<AtomicBool>,
}

impl SessionState {
    /// The observer's scope for a request (with its `id`) or notification
    /// from the server, if an observer watches.
    fn receive(
        &self,
        id: Option<&RequestId>,
        method: &str,
        params: Option<&Value>,
    ) -> Option<Box<dyn crate::InboundScope>> {
        let observer = self.observer.as_ref()?;
        let negotiated = self.negotiated.lock().clone();
        Some(observer.receive(&crate::InboundRequest {
            id,
            method,
            params: params.and_then(Value::as_object),
            protocol_version: self.settled.load(Ordering::Acquire).then_some(&negotiated),
            network: self.network.as_ref(),
        }))
    }
}

/// Finish an observed server request with the client's `reply`, and hand
/// the reply on to be written.
fn answered(
    scope: Option<Box<dyn crate::InboundScope>>,
    reply: JsonRpcResponse,
) -> Option<JsonRpcMessage> {
    if let Some(scope) = scope {
        match &reply.error {
            Some(error) => scope.finish(Err(error)),
            None => scope.finish(Ok(reply.result.as_ref().unwrap_or(&Value::Null))),
        }
    }
    Some(JsonRpcMessage::Response(reply))
}

/// A notification on its way to the client's handlers: the elicitation it
/// completes, if it is one this client was sent, and the observer's scope.
type Note = (
    JsonRpcNotification,
    Option<String>,
    Option<Box<dyn crate::InboundScope>>,
);

/// Outcome of writing one outbound frame to the transport in [`actor`].
enum SendOutcome {
    Sent,
    Failed(String),
    TimedOut,
    Shutdown,
}

/// Write one frame via `transport.send_with`, polling once via `now_or_never()`
/// before arming a 30s Tokio timer so uncontended pipe/channel writes skip the
/// timer wheel entirely.
async fn send_frame_with_timeout<T: Transport>(
    transport: &mut T,
    msg: JsonRpcMessage,
    facts: Extensions,
    shutdown: &tokio_util::sync::CancellationToken,
) -> SendOutcome {
    use futures::FutureExt as _;
    if shutdown.is_cancelled() {
        return SendOutcome::Shutdown;
    }
    let mut fut = std::pin::pin!(transport.send_with(msg, facts));
    if let Some(result) = fut.as_mut().now_or_never() {
        return match result {
            Ok(()) => SendOutcome::Sent,
            Err(e) => SendOutcome::Failed(e.to_string()),
        };
    }
    tokio::select! {
        () = shutdown.cancelled() => SendOutcome::Shutdown,
        result = tokio::time::timeout(Duration::from_secs(30), fut) => match result {
            Ok(Ok(())) => SendOutcome::Sent,
            Ok(Err(e)) => SendOutcome::Failed(e.to_string()),
            Err(_) => SendOutcome::TimedOut,
        },
    }
}

/// Write an inline reply via `transport.send`, polling once via
/// `now_or_never()` before arming a 30s Tokio timer.
async fn send_reply_with_timeout<T: Transport>(
    transport: &mut T,
    reply: JsonRpcMessage,
    shutdown: &tokio_util::sync::CancellationToken,
) -> bool {
    use futures::FutureExt as _;
    if shutdown.is_cancelled() {
        return false;
    }
    let mut fut = std::pin::pin!(transport.send(reply));
    if let Some(result) = fut.as_mut().now_or_never() {
        return result.is_ok();
    }
    tokio::select! {
        () = shutdown.cancelled() => false,
        result = tokio::time::timeout(Duration::from_secs(30), fut) => {
            matches!(result, Ok(Ok(())))
        }
    }
}

async fn actor<T>(
    mut transport: T,
    mut outbound: mpsc::Receiver<Frame>,
    state: SessionState,
    lifecycle: (
        tokio_util::sync::CancellationToken,
        tokio_util::sync::CancellationToken,
    ),
) where
    T: Transport,
{
    let (shutdown, done) = lifecycle;
    let _done = done.drop_guard();
    // However the actor ends, a panic included, every waiting caller learns
    // the connection is gone now, not when its own timeout runs out.
    let _pending = ClearOnDrop(Arc::clone(&state.pending));
    let mut dispatch = Dispatch::new(
        &state.handler,
        transport.capabilities().streamable_http,
        turbomcp_core::CancellationToken::new(),
    );
    // Why the transport refused a write, when that is what ended the
    // connection: the waiting callers are told this rather than `Closed`.
    let mut refused: Option<String> = None;
    let mut was_answering = false;
    // Coarse 250ms deadline ticker, active only while coarse-managed requests
    // are in flight so idle connections wake zero times.
    let mut sweep: Option<tokio::time::Interval> = None;
    loop {
        // Parked task requests whose task was announced, or whose wait ran
        // out: routed now, and never parked again.
        let mut failed = false;
        while let Some((request, related)) = dispatch.replay.pop_front() {
            dispatch.replaying = true;
            let reply = route_inbound(
                JsonRpcMessage::Request(request),
                None,
                related.as_ref(),
                &state,
                &mut dispatch,
            );
            dispatch.replaying = false;
            if let Some(reply) = reply {
                dispatch.last_written = None;
                if !send_reply_with_timeout(&mut transport, reply, &shutdown).await {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            break;
        }
        let park_deadline = if dispatch.parked.is_empty() {
            None
        } else {
            dispatch
                .parked
                .values()
                .flatten()
                .map(|parked| parked.since + PARK_FOR)
                .min()
        };
        if state.pending.has_coarse() {
            if sweep.is_none() {
                let mut interval = tokio::time::interval_at(
                    tokio::time::Instant::now() + COARSE_SWEEP_INTERVAL,
                    COARSE_SWEEP_INTERVAL,
                );
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                sweep = Some(interval);
            }
        } else {
            sweep = None;
        }
        // Only publish while answering server requests and once on
        // returning to idle. Ordinary request/response traffic needs no
        // watch write lock on either side of the round trip.
        if was_answering || !dispatch.inflight.is_empty() {
            was_answering = !dispatch.inflight.is_empty();
            let mut answering = Answering::default();
            for Inflight { related, .. } in dispatch.inflight.values() {
                match related {
                    Some(id) => *answering.by_request.entry(id.clone()).or_default() += 1,
                    None => answering.unattributed += 1,
                }
            }
            state.inbound.send_if_modified(|n| {
                let changed = *n != answering;
                *n = answering;
                changed
            });
        }
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = async {
                if let Some(interval) = sweep.as_mut() {
                    interval.tick().await;
                }
            }, if sweep.is_some() => {
                state
                    .pending
                    .sweep_expired(&dispatch.inflight, state.input_timeout);
            },
            () = async {
                if let Some(deadline) = park_deadline {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if park_deadline.is_some() => {
                // No task was announced for these in time: route them as
                // they are (to the client's own handler, or refused).
                let now = tokio::time::Instant::now();
                let mut expired = Vec::new();
                dispatch.parked.retain(|_, waiting| {
                    waiting.retain(|parked| {
                        let keep = parked.since + PARK_FOR > now;
                        if !keep {
                            expired.push((parked.request.clone(), parked.related.clone()));
                        }
                        keep
                    });
                    !waiting.is_empty()
                });
                dispatch.replay.extend(expired);
            },
            Some(finished) = dispatch.requests.join_next(), if !dispatch.requests.is_empty() => {
                // An aborted task (the server cancelled it) was already
                // forgotten when it was aborted.
                if let Ok(id) = finished {
                    dispatch.inflight.remove(&id);
                }
            },
            // Outbound: drain up to `OUTBOUND_BATCH` ready frames to put on the wire.
            out = outbound.recv() => {
                match out {
                    // Cancellation abandons this frame even though it has
                    // already left the channel. That is the opposite of the
                    // server driver, which owes callers a drain window and so
                    // must finish a write it has started — deliberately, and
                    // not an oversight: `close()` is documented as "cancel this
                    // connection", so it has to return promptly rather than
                    // wait out a stalled peer for the write timeout below.
                    Some(first) => {
                        let mut frame = first;
                        let mut batch_ended = false;
                        for idx in 0..OUTBOUND_BATCH {
                            let Frame { msg, facts, sent } = frame;
                            abort_related_if_cancelled(&msg, &mut dispatch);
                            dispatch.last_written = match &msg {
                                JsonRpcMessage::Request(request) => Some(request.id.clone()),
                                _ => None,
                            };
                            match send_frame_with_timeout(&mut transport, msg, facts, &shutdown).await {
                                SendOutcome::Sent => {
                                    if let Some(sent) = sent {
                                        sent.written(Ok(()));
                                    }
                                }
                                SendOutcome::Failed(reason) => {
                                    tracing::debug!(error = %reason, "client transport send_with failed; closing");
                                    if let Some(sent) = sent {
                                        sent.written(Err(ClientError::Transport(reason.clone())));
                                    }
                                    refused = Some(reason);
                                    batch_ended = true;
                                    break;
                                }
                                SendOutcome::TimedOut => {
                                    tracing::debug!("client transport send_with timed out; closing");
                                    if let Some(sent) = sent {
                                        sent.written(Err(ClientError::Timeout));
                                    }
                                    batch_ended = true;
                                    break;
                                }
                                SendOutcome::Shutdown => {
                                    batch_ended = true;
                                    break;
                                }
                            }
                            if idx + 1 == OUTBOUND_BATCH {
                                break;
                            }
                            match outbound.try_recv() {
                                Ok(next) => frame = next,
                                Err(mpsc::error::TryRecvError::Empty) => break,
                                Err(mpsc::error::TryRecvError::Disconnected) => {
                                    batch_ended = true;
                                    break;
                                }
                            }
                        }
                        if batch_ended {
                            break;
                        }
                    }
                    // All Connection handles dropped — nothing more to send.
                    None => break,
                }
            }
            // Inbound: the next frame from the server.
            frame = transport.recv_with() => {
                match frame {
                    Ok(Some((msg, facts))) => {
                        let related = facts
                            .get::<turbomcp_service::RelatedRequest>()
                            .map(|r| r.0.clone());
                        let failure = facts.get::<turbomcp_service::TransportFailure>().cloned();
                        if let Some(reply) =
                            route_inbound(msg, failure, related.as_ref(), &state, &mut dispatch)
                        {
                            dispatch.last_written = None;
                            if !send_reply_with_timeout(&mut transport, reply, &shutdown).await {
                                break;
                            }
                        }
                    }
                    Ok(None) => break, // clean EOF
                    Err(e) => match T::invalid_frame(e) {
                        Ok(bad) => {
                            if let Some(reply) = invalid_from_server(&bad, &state.pending) {
                                dispatch.last_written = None;
                                if !send_reply_with_timeout(&mut transport, reply, &shutdown).await {
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "client transport recv failed; closing");
                            break;
                        }
                    },
                }
            }
        }
    }

    // Connection is down: drop every waiting oneshot sender. A caller blocked in
    // `request` sees its receiver close and returns `ClientError::Closed`.
    // This happens *before* the close below, which can block on I/O — a caller
    // must learn the connection died promptly, not after a shutdown round trip.
    // No new request may be accepted after pending calls are drained. Keeping
    // this receiver open during transport.close allowed a late registration
    // to enqueue successfully after the only pending cleanup had already run.
    outbound.close();
    let waiting = state.pending.take_all();
    if let Some(reason) = refused {
        for waiter in waiting.into_values() {
            let _ = waiter
                .reply
                .send(Err(ClientError::Transport(reason.clone())));
        }
    }

    // Shut the transport down deliberately rather than by drop. Each transport
    // owes the peer something on the way out that dropping a socket does not
    // deliver: HTTP sends the spec's `DELETE` to terminate its session (absent
    // it, a long-lived server accumulates one session per client that ever
    // connected), and WebSocket sends its Close frame. Best-effort — the
    // connection is already going away, so a failure here has no one to tell.
    dispatch.cancel_root.cancel();
    dispatch.requests.abort_all();
    while dispatch.requests.join_next().await.is_some() {}
    state.subscriptions.lose_all();
    if let Some(notifier) = dispatch.notifier.take() {
        notifier.abort();
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), transport.close()).await;
}

/// How long one request's timeout stays stopped while the client answers a
/// server request of its: long enough for a person to read and answer an
/// elicitation, short of forever.
pub(crate) const DEFAULT_INPUT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The server→client requests in their handlers, by whose they are.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Answering {
    /// Those the transport said belong to one of our requests.
    by_request: HashMap<RequestId, usize>,
    /// Those nothing attributes (stdio, WebSocket, a task's), which may
    /// belong to any request in flight.
    unattributed: usize,
}

impl Answering {
    /// Whether request `id` waits on the client rather than the server.
    fn pauses(&self, id: &RequestId) -> bool {
        self.unattributed > 0 || self.by_request.contains_key(id)
    }
}

/// Drops every waiting caller's sender when the actor ends.
struct ClearOnDrop(Arc<PendingTable>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// How many server→client requests this client may hold at once, in
/// handlers or parked until their task is announced. Past it a request is
/// answered `-32603` at once, rather than the connection closing.
const MAX_INBOUND_REQUESTS: usize = 64;

/// How many notifications may wait for the handler. Past it one is dropped
/// with a warning, rather than the connection closing.
const NOTIFICATION_QUEUE: usize = 1024;

/// How long a task's request waits for the result that names the task.
const PARK_FOR: Duration = Duration::from_secs(2);

/// A task's request that arrived before the task was announced.
struct Parked {
    since: tokio::time::Instant,
    request: JsonRpcRequest,
    related: Option<RequestId>,
}

/// The task a `2025-11-25` task's request names (`related-task`).
fn related_task_id(req: &JsonRpcRequest) -> Option<&str> {
    req.params
        .as_ref()?
        .get("_meta")?
        .get(turbomcp_core::meta::keys::RELATED_TASK)?
        .get("taskId")?
        .as_str()
}

/// One server→client request in its handler.
struct Inflight {
    abort: AbortHandle,
    /// The request of ours it belongs to, when the transport said.
    related: Option<RequestId>,
    /// Its handler's cancellation, fired when the server cancels it.
    cancel: turbomcp_core::CancellationToken,
}

/// Where inbound work goes once the actor has read it.
struct Dispatch {
    /// Notifications, in arrival order, for the one task that delivers them.
    /// Each used to be its own task, so progress could reach the handler at
    /// 90% before 10%, and a burst past 128 closed the connection.
    notes: Option<mpsc::Sender<Note>>,
    notifier: Option<tokio::task::JoinHandle<()>>,
    /// Notifications dropped since the handler last kept up.
    dropping: u64,
    /// Server→client requests in their handlers, each task yielding its id.
    requests: JoinSet<RequestId>,
    /// The same requests by id, so a `notifications/cancelled` can stop one.
    inflight: HashMap<RequestId, Inflight>,
    /// Task requests waiting for their task to be announced, by task id.
    parked: HashMap<String, Vec<Parked>>,
    /// Parked requests ready to be routed again.
    replay: std::collections::VecDeque<(JsonRpcRequest, Option<RequestId>)>,
    /// Set while routing a replayed request, which is never parked twice.
    replaying: bool,
    /// Parent of each handler's [`HandlerContext::cancellation`]: fired when
    /// the connection ends.
    cancel_root: turbomcp_core::CancellationToken,
    /// Whether the transport is Streamable HTTP, where on 2026-07-28 "The
    /// client MUST NOT send JSON-RPC responses".
    http: bool,
    /// The request the last frame written to the server was, if it was one:
    /// what an error the server sends without an id can be about.
    last_written: Option<RequestId>,
}

impl Dispatch {
    /// The server requests this client holds: in their handlers, or parked
    /// until their task is announced. Uses `self.requests.len()` (live spawned
    /// tasks) rather than `self.inflight.len()` so no map mutation can undercount.
    fn held(&self) -> usize {
        self.requests.len() + self.parked.values().map(Vec::len).sum::<usize>()
    }

    /// Whether `id` is already in flight, parked, or queued for replay.
    fn has_inbound_id(&self, id: &RequestId) -> bool {
        self.inflight.contains_key(id)
            || self.parked.values().flatten().any(|p| p.request.id == *id)
            || self.replay.iter().any(|(req, _)| req.id == *id)
    }

    /// Remove any parked request matching `id` (e.g. on `notifications/cancelled`).
    fn remove_parked(&mut self, id: &RequestId) -> bool {
        let mut removed = false;
        self.parked.retain(|_, waiting| {
            let before = waiting.len();
            waiting.retain(|p| p.request.id != *id);
            if waiting.len() != before {
                removed = true;
            }
            !waiting.is_empty()
        });
        removed
    }

    /// Abort any inbound server requests attributed to an outbound client
    /// request that was cancelled or abandoned.
    fn abort_related(&mut self, outbound_id: &RequestId) {
        let to_abort: Vec<RequestId> = self
            .inflight
            .iter()
            .filter(|(_, entry)| entry.related.as_ref() == Some(outbound_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in to_abort {
            if let Some(entry) = self.inflight.remove(&id) {
                entry.cancel.cancel();
                entry.abort.abort();
            }
        }
        self.parked.retain(|_, waiting| {
            waiting.retain(|p| p.related.as_ref() != Some(outbound_id));
            !waiting.is_empty()
        });
    }

    fn new(
        handler: &ClientHandlers,
        http: bool,
        cancel_root: turbomcp_core::CancellationToken,
    ) -> Self {
        let (notes, notifier) = if handler.elicitation.is_some()
            || handler.notifications.is_some()
            || !handler.extensions.is_empty()
        {
            let (tx, rx) = mpsc::channel(NOTIFICATION_QUEUE);
            let task = tokio::spawn(deliver_notifications(rx, handler.clone()));
            (Some(tx), Some(task))
        } else {
            (None, None)
        };
        Self {
            notes,
            notifier,
            dropping: 0,
            requests: JoinSet::new(),
            inflight: HashMap::new(),
            parked: HashMap::new(),
            replay: std::collections::VecDeque::new(),
            replaying: false,
            cancel_root,
            http,
            last_written: None,
        }
    }
}

/// If `msg` is an outbound `notifications/cancelled`, abort any in-flight
/// inbound server requests tied to that outbound request id.
fn abort_related_if_cancelled(msg: &JsonRpcMessage, dispatch: &mut Dispatch) {
    if let JsonRpcMessage::Notification(n) = msg
        && n.method == notification::CANCELLED
        && let Some(id) = n
            .params
            .as_ref()
            .and_then(|p| p.get("requestId"))
            .and_then(|v| serde_json::from_value::<RequestId>(v.clone()).ok())
    {
        dispatch.abort_related(&id);
    }
}

/// Hand each notification to the handlers, one at a time, in order.
async fn deliver_notifications(mut notes: mpsc::Receiver<Note>, handler: ClientHandlers) {
    use tracing::Instrument as _;
    while let Some((n, completed_elicitation, scope)) = notes.recv().await {
        let method = n.method.clone();
        let span = scope
            .as_ref()
            .map_or_else(tracing::Span::none, |scope| scope.span());
        // A handler that panics loses that one notification, not every one
        // after it: the task used to end, and later notifications were
        // dropped without a word.
        let delivered = turbomcp_service::spi::catch_panic(async {
            // `elicitation/complete` reaches the elicitation handler's
            // dedicated hook; everything reaches the notification observer.
            if let (Some(h), Some(id)) = (&handler.elicitation, completed_elicitation) {
                h.on_elicitation_complete(id).await;
            }
            // An extension's own notifications are its alone.
            if let Some(extension) = handler.claiming_notification(&n.method) {
                extension.on_notification(&n.method, n.params).await;
            } else if let Some(h) = &handler.notifications {
                crate::handler::deliver_notification(h.as_ref(), n.method, n.params).await;
            }
        })
        .instrument(span)
        .await;
        match delivered {
            Ok(()) => {
                if let Some(scope) = scope {
                    scope.finish(Ok(&Value::Null));
                }
            }
            Err(panic) => {
                tracing::error!(panic, method = %method, "notification handler panicked");
                if let Some(scope) = scope {
                    scope.finish(Err(&JsonRpcError {
                        code: turbomcp_core::codes::INTERNAL_ERROR,
                        message: "the notification handler panicked".to_owned(),
                        data: None,
                    }));
                }
            }
        }
    }
}

/// Route one inbound frame. Returns `Some(reply)` for an *inline* reply the
/// actor must write (`ping`, and the no-handler `-32601` case); handled
/// server→client requests are dispatched on a spawned task that replies via
/// `weak_out`.
fn route_inbound(
    msg: JsonRpcMessage,
    failure: Option<turbomcp_service::TransportFailure>,
    related: Option<&RequestId>,
    state: &SessionState,
    dispatch: &mut Dispatch,
) -> Option<JsonRpcMessage> {
    let SessionState {
        pending,
        handler,
        weak_out,
        cache,
        negotiated,
        progress,
        subscriptions,
        inbound: _,
        input,
        tools_generation,
        input_timeout,
        observer: _,
        network: _,
        settled: _,
    } = state;
    // A notification is watched from here until the client is done with it:
    // here, or once its handlers have had it.
    let mut noted = match &msg {
        JsonRpcMessage::Notification(n) => state.receive(None, &n.method, n.params.as_ref()),
        _ => None,
    };
    match msg {
        JsonRpcMessage::Response(resp) => {
            // A call with its own handlers that became a `2025-11-25` task:
            // the task's requests are the call's from this frame on.
            if !input.is_empty()
                && let Some(id) = &resp.id
                && let Some(task_id) = resp
                    .result
                    .as_ref()
                    .filter(|r| r.get("content").is_none())
                    .and_then(|r| r.get("task"))
                    .and_then(|t| t.get("taskId"))
                    .and_then(Value::as_str)
            {
                input.became_task(id, task_id);
                // Its questions that came first can be answered now.
                if let Some(parked) = dispatch.parked.remove(task_id) {
                    dispatch
                        .replay
                        .extend(parked.into_iter().map(|p| (p.request, p.related)));
                }
            }
            complete_pending(
                resp,
                pending,
                subscriptions,
                failure,
                dispatch.last_written.as_ref(),
            );
            None
        }
        // Progress for a call that asked for it goes to that call, in order.
        JsonRpcMessage::Notification(n)
            if n.method == notification::PROGRESS && progress.deliver(n.params.as_ref()) =>
        {
            if let Some(scope) = noted.take() {
                scope.finish(Ok(&Value::Null));
            }
            None
        }
        JsonRpcMessage::Notification(n) => {
            // `subscriptions/listen` is answered by its acknowledgement, not by
            // a JSON-RPC response (only failures answer in band), so the ack is
            // what completes the waiting request. It still reaches the handler
            // below like any other notification. Only a listen request is
            // answered this way: an ack naming any other request of ours (a
            // server echoing the wrong id) would resolve it with the ack.
            if n.method == notification::SUBSCRIPTIONS_ACKNOWLEDGED
                && let Some(id) = acknowledged_subscription_id(n.params.as_ref())
                && subscriptions.contains(&id)
            {
                complete_pending_ok(&id, n.params.clone().unwrap_or(Value::Null), pending);
            }
            // Invalidate cached responses the notification obsoletes, then
            // hand it to the user's handler (default: ignore).
            if let Some(cache) = cache {
                cache.on_notification(&n.method);
            }
            if n.method == notification::TOOLS_LIST_CHANGED {
                tools_generation.fetch_add(1, Ordering::AcqRel);
            }
            // "Receivers of cancellation notifications SHOULD: Stop processing
            // the cancelled request; Free associated resources; Not send a
            // response for the cancelled request." The server gave up on one
            // of its own requests to us: stop the handler, and its reply with it.
            if n.method == notification::CANCELLED
                && let Some(id) = n
                    .params
                    .as_ref()
                    .and_then(|p| p.get("requestId"))
                    .and_then(|id| serde_json::from_value::<RequestId>(id.clone()).ok())
            {
                if let Some(inflight) = dispatch.inflight.remove(&id) {
                    inflight.cancel.cancel();
                    inflight.abort.abort();
                } else if !dispatch.remove_parked(&id) {
                    // Naming one of *our* requests: a `subscriptions/listen`
                    // the server is tearing down, which it does by "sending
                    // `notifications/cancelled` referencing the listen
                    // request's ID". On stdio nothing else ever ends it.
                    subscriptions.cancel_from_server(&id);
                }
            }
            // "Clients MUST ignore completion notifications for unknown or
            // already-completed elicitation IDs." Claiming the id here, once,
            // is what makes both halves of that true: an id this client was
            // never sent is not in the set, and a second notification for the
            // same id no longer is.
            let recognized = (n.method == notification::ELICITATION_COMPLETE)
                .then(|| {
                    n.params
                        .as_ref()
                        .and_then(|p| p.get("elicitationId"))
                        .and_then(Value::as_str)
                        .filter(|id| handler.claim_elicitation(id))
                        .map(ToOwned::to_owned)
                })
                .flatten();
            // A subscription's notifications go to its handle, and on to the
            // notification observer below like everything else.
            subscriptions.deliver(&n);
            match &dispatch.notes {
                None => {
                    tracing::trace!(method = %n.method, "client received notification (no handler)");
                    if let Some(scope) = noted {
                        scope.finish(Ok(&Value::Null));
                    }
                }
                Some(notes) => match notes.try_send((n, recognized, noted)) {
                    Ok(()) => dispatch.dropping = 0,
                    // Said once per stretch of falling behind, not per drop.
                    Err(mpsc::error::TrySendError::Full((_, _, scope))) => {
                        dispatch.dropping += 1;
                        if dispatch.dropping == 1 {
                            tracing::warn!(
                                "notification handler is {NOTIFICATION_QUEUE} behind; dropping notifications"
                            );
                        }
                        if let Some(scope) = scope {
                            scope.finish(Err(&JsonRpcError {
                                code: turbomcp_core::codes::INTERNAL_ERROR,
                                message: "the notification handler fell behind; dropped".to_owned(),
                                data: None,
                            }));
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                },
            }
            None
        }
        // `2026-07-28` removed `ping` and all server→client requests: on
        // Streamable HTTP the client MUST NOT send JSON-RPC responses at all
        // (`None`), while on stdio/WebSocket every server request (including
        // `ping`) is rejected with `METHOD_NOT_FOUND`.
        JsonRpcMessage::Request(req)
            if dispatch.http && *negotiated.lock() == ProtocolVersion::V2026_07_28 =>
        {
            // Only a non-compliant server sends a request here, and there is
            // no way to answer it that the spec allows.
            tracing::debug!(method = %req.method, "server request on a wire with no replies; ignored");
            None
        }
        // The spec forbids reusing an id within a session. Answering this one
        // too, even with an error or a ping's `{}`, would give the id two
        // answers, and the server would take whichever came first as the
        // answer to the first. Checked before every arm that answers.
        JsonRpcMessage::Request(req) if dispatch.has_inbound_id(&req.id) => {
            tracing::warn!(id = ?req.id, method = %req.method, "server reused the id of a request still in flight; ignored");
            None
        }
        JsonRpcMessage::Request(req) if *negotiated.lock() == ProtocolVersion::V2026_07_28 => {
            tracing::debug!(method = %req.method, "server request on 2026-07-28; refused");
            answered(
                state.receive(Some(&req.id), &req.method, req.params.as_ref()),
                JsonRpcResponse::error(
                    req.id,
                    JsonRpcError {
                        code: turbomcp_core::codes::METHOD_NOT_FOUND,
                        message: format!("method `{}` is not supported on 2026-07-28", req.method),
                        data: None,
                    },
                ),
            )
        }
        // Liveness is a protocol obligation on stateful revisions: "the
        // receiver MUST respond promptly with an empty response" (ping spec),
        // so it is answered here, inline, whether or not this client installed
        // a handler — and without queueing behind one that is busy asking a
        // human something, which would defeat the point of a ping.
        JsonRpcMessage::Request(req) if req.method == request::PING => answered(
            state.receive(Some(&req.id), &req.method, req.params.as_ref()),
            JsonRpcResponse::success(req.id, serde_json::json!({})),
        ),
        JsonRpcMessage::Request(req) if dispatch.held() >= MAX_INBOUND_REQUESTS => {
            tracing::warn!(method = %req.method, "too many server requests in flight; refusing one");
            answered(
                state.receive(Some(&req.id), &req.method, req.params.as_ref()),
                JsonRpcResponse::error(
                    req.id,
                    JsonRpcError {
                        code: turbomcp_core::codes::INTERNAL_ERROR,
                        message: "client is busy: too many server requests in flight".to_owned(),
                        data: None,
                    },
                ),
            )
        }
        JsonRpcMessage::Request(req)
            if !dispatch.replaying
                && related_task_id(&req).is_some_and(|task| input.may_become(task)) =>
        {
            // A task's question ahead of the result that names the task: held
            // until that result arrives (or `PARK_FOR` passes), rather than
            // answered by whoever could be named now.
            let task = related_task_id(&req).unwrap_or_default().to_owned();
            dispatch.parked.entry(task).or_default().push(Parked {
                since: tokio::time::Instant::now(),
                request: req,
                related: related.cloned(),
            });
            None
        }
        JsonRpcMessage::Request(req) => {
            let scope = state.receive(Some(&req.id), &req.method, req.params.as_ref());
            // SEP-2260: a request that belongs to a call made with its own
            // handlers goes to them (see `crate::input`).
            let only_pending = pending.only_key();
            // The task a `2025-11-25` task's request names says whose it is
            // where no stream does (stdio, WebSocket).
            let task = req
                .params
                .as_ref()
                .and_then(|p| p.get("_meta"))
                .and_then(|m| m.get(turbomcp_core::meta::keys::RELATED_TASK))
                .and_then(|t| t.get("taskId"))
                .and_then(serde_json::Value::as_str)
                .map(|id| RouteKey::Task(id.to_owned()));
            let keys: Vec<RouteKey> = related
                .cloned()
                .map(RouteKey::Request)
                .into_iter()
                .chain(task)
                .collect();
            let handler = match input.answerer(&keys, handler, only_pending.as_ref()) {
                Answerer::Handlers(handlers) => handlers,
                Answerer::Ambiguous if handler.answers(&req.method) => handler.clone(),
                Answerer::Ambiguous => {
                    tracing::warn!(
                        method = %req.method,
                        "a server request with several calls in flight could belong to any; refused"
                    );
                    return answered(
                        scope,
                        JsonRpcResponse::error(
                            req.id,
                            JsonRpcError {
                                code: turbomcp_core::codes::INTERNAL_ERROR,
                                message: format!(
                                    "cannot tell which of several calls in flight this {} belongs to",
                                    req.method
                                ),
                                data: None,
                            },
                        ),
                    );
                }
            };
            match !handler.answers(&req.method) {
                // Dispatch on a task so a slow handler (user interaction) doesn't
                // head-of-line-block inbound reads; reply via the WeakSender.
                // `dispatch_server_request` answers `-32601` for a method whose own
                // handler is unregistered, so an unrelated one being present cannot
                // make this client look more capable than it declared.
                false => {
                    // Claim the id before the dispatch task starts: a server that
                    // answers its own URL-mode elicitation immediately would
                    // otherwise race the registration and lose the completion.
                    let version = negotiated.lock().clone();
                    handler.expect_elicitation(&version, &req.method, req.params.as_ref());
                    let handlers = handler.clone();
                    let weak_out = weak_out.clone();
                    let request_id = req.id.clone();
                    // A request a task made answers with the task named too: "All
                    // requests, notifications, and responses related to a task
                    // MUST include the `io.modelcontextprotocol/related-task` key".
                    let related_task = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("_meta"))
                        .and_then(|m| m.get(turbomcp_core::meta::keys::RELATED_TASK))
                        .cloned();
                    let cancel = dispatch.cancel_root.child_token();
                    let origin = match related {
                        Some(outbound_id) => {
                            InboundStreamOrigin::OutboundRequest(outbound_id.clone())
                        }
                        None => InboundStreamOrigin::Unassociated,
                    };
                    let ctx =
                        HandlerContext::new(version.clone(), req.params.as_ref(), cancel.clone())
                            .with_request_id(req.id.clone())
                            .with_origin(origin);
                    let input_timeout = *input_timeout;
                    let span = scope
                        .as_ref()
                        .map_or_else(tracing::Span::none, |scope| scope.span());
                    let task =
                        dispatch.requests.spawn(async move {
                            use tracing::Instrument as _;
                            let id = req.id.clone();
                            // `dispatch_server_request` answers a panicking
                            // handler with `-32603` itself. A handler that never
                            // answers (a dialog nobody sees) held one of the
                            // `MAX_INBOUND_REQUESTS` slots until the server
                            // thought to cancel, which it only SHOULD: past the
                            // input timeout it is stopped and the server told.
                            let outcome = tokio::time::timeout(
                                input_timeout,
                                dispatch_server_request(&handlers, &ctx, &req.method, req.params)
                                    .instrument(span),
                            )
                            .await
                            .unwrap_or_else(|_elapsed| {
                                ctx.cancellation.cancel();
                                tracing::warn!(
                                    method = %req.method,
                                    "client handler did not answer within the input timeout; answering -32603"
                                );
                                Err(JsonRpcError {
                                    code: turbomcp_core::codes::INTERNAL_ERROR,
                                    message: format!(
                                        "the client did not answer {} within {input_timeout:?}",
                                        req.method
                                    ),
                                    data: None,
                                })
                            });
                            if let Some(scope) = scope {
                                scope.finish(outcome.as_ref());
                            }
                            let reply = match outcome {
                                Ok(mut value) => {
                                    if let (Some(task), Some(result)) =
                                        (related_task, value.as_object_mut())
                                        && let Some(meta) = result
                                            .entry("_meta")
                                            .or_insert_with(|| serde_json::json!({}))
                                            .as_object_mut()
                                    {
                                        meta.insert(
                                            turbomcp_core::meta::keys::RELATED_TASK.to_owned(),
                                            task,
                                        );
                                    }
                                    JsonRpcResponse::success(id.clone(), value)
                                }
                                Err(err) => JsonRpcResponse::error(id.clone(), err),
                            };
                            if let Some(tx) = weak_out.upgrade() {
                                let _ = tx
                                    .send(Frame::new(JsonRpcMessage::Response(reply), Extensions::new()))
                                    .await;
                            }
                            id
                        });
                    dispatch.inflight.insert(
                        request_id,
                        Inflight {
                            abort: task,
                            related: related.cloned(),
                            cancel,
                        },
                    );
                    None
                }
                // No handler configured: refuse politely rather than hang the server.
                // For `elicitation/create` on revisions supporting elicitation,
                // the spec prescribes `INVALID_PARAMS` for any undeclared mode
                // even when no elicitation capability was declared at all.
                true => {
                    tracing::debug!(method = %req.method, "server→client request with no handler");
                    let err = if req.method == request::ELICITATION_CREATE
                        && negotiated.lock().supports_elicitation()
                    {
                        crate::handler::undeclared_elicitation_error(req.params.as_ref())
                    } else {
                        JsonRpcError {
                            code: turbomcp_core::codes::METHOD_NOT_FOUND,
                            message: format!("method not found: {}", req.method),
                            data: None,
                        }
                    };
                    answered(scope, JsonRpcResponse::error(req.id, err))
                }
            }
        }
    }
}

/// The listen request id an acknowledgement names, from its `_meta`.
///
/// The subscriptions spec pins this to the listen request's JSON-RPC id
/// **verbatim** — a number stays a number — so it round-trips through
/// `RequestId`'s untagged representation.
fn acknowledged_subscription_id(params: Option<&Value>) -> Option<RequestId> {
    let raw = params?.get("_meta")?.get(meta::keys::SUBSCRIPTION_ID)?;
    serde_json::from_value(raw.clone()).ok()
}

/// Complete a waiting request with a successful value, if one is waiting.
fn complete_pending_ok(id: &RequestId, value: Value, pending: &Arc<PendingTable>) {
    let waiter = pending.remove(id);
    if let Some(waiter) = waiter {
        let _ = waiter.reply.send(Ok(value));
    }
}

/// Convert a JSON-RPC response plus any local [`TransportFailure`] into the
/// caller's [`ClientResult`].
fn response_to_outcome(
    resp: JsonRpcResponse,
    failure: Option<turbomcp_service::TransportFailure>,
) -> ClientResult<Value> {
    match (failure, resp.error) {
        (Some(turbomcp_service::TransportFailure::StreamLost), _) => Err(ClientError::StreamLost),
        (Some(turbomcp_service::TransportFailure::Http(err)), _) => {
            Err(ClientError::Http(Box::new(err)))
        }
        (Some(other), _) => Err(ClientError::Protocol(other.to_string())),
        (None, Some(err)) => Err(ClientError::Rpc(err)),
        (None, None) => Ok(resp.result.unwrap_or(Value::Null)),
    }
}

/// What a client does with one bad frame from the server, which never costs
/// it the connection: a stdio server that prints a banner, or answers with a
/// shape this SDK can't decode, is still a server worth talking to.
///
/// - A broken *response* fails the request waiting on its id right away,
///   rather than leaving the caller to wait out its timeout.
/// - A broken *request* the server can be told about (its id was readable)
///   gets its Invalid Request answer, which is the reply returned here.
/// - Anything else (a banner line, an unreadable id) is skipped. Answering
///   stray stdout noise with error frames would only give the server
///   something to choke on.
fn invalid_from_server(bad: &InvalidFrame, pending: &Arc<PendingTable>) -> Option<JsonRpcMessage> {
    tracing::warn!(error = %bad, "invalid frame from server; skipping it");
    let id = bad.id.as_ref()?;
    if bad.is_response {
        let waiter = pending.remove(id);
        if let Some(waiter) = waiter {
            let _ = waiter.reply.send(Err(ClientError::Decode(format!(
                "the server's response was not a valid JSON-RPC message: {bad}"
            ))));
        }
        return None;
    }
    bad.response().map(Into::into)
}

/// Deliver a response to the request waiting on its id, if any.
/// `last_written` is the request the last frame written was, if it was one.
fn complete_pending(
    resp: JsonRpcResponse,
    pending: &Arc<PendingTable>,
    subscriptions: &SubscriptionRoutes,
    failure: Option<turbomcp_service::TransportFailure>,
    last_written: Option<&RequestId>,
) {
    let waiter = {
        let mut map = pending.map.lock();
        let removed = match &resp.id {
            // An error with no id: the server couldn't read a frame of ours
            // well enough to find one. With a single request outstanding,
            // and that request the last frame written, it is that one's;
            // failing it now beats letting it wait out its timeout (a legacy
            // server answering `server/discover` with `id: null` cost the
            // probe five seconds). After a reply or a notification of ours
            // it may be about that frame instead, and with several requests
            // outstanding it names none of them.
            None if resp.error.is_some()
                && map.len() == 1
                && last_written.is_some_and(|id| map.contains_key(id)) =>
            {
                last_written.and_then(|id| map.remove(id))
            }
            None => {
                tracing::warn!(error = ?resp.error, "server answered an unreadable frame");
                return;
            }
            // Exact first; then the same integer spelled the other way (`1`
            // echoed as `"1"`), which the base protocol forbids but some
            // peers do. A tolerated id can't name some other request: ours
            // are all integers.
            Some(id) => map.remove(id).or_else(|| {
                let coerced = match id {
                    RequestId::String(s) => s.parse::<i64>().ok().map(RequestId::Number),
                    RequestId::Number(n) => Some(RequestId::String(n.to_string())),
                };
                coerced.and_then(|id| map.remove(&id))
            }),
        };
        if removed.as_ref().is_some_and(|e| e.deadline.is_some()) {
            pending.coarse.fetch_sub(1, Ordering::Release);
        }
        removed
    };
    let Some(id) = &resp.id else {
        if let (Some(waiter), Some(error)) = (waiter, resp.error) {
            let _ = waiter.reply.send(Err(ClientError::Rpc(error)));
        }
        return;
    };
    let Some(waiter) = waiter else {
        // A listen request completes at its acknowledgement; a response to it
        // afterwards is either the server closing the subscription gracefully
        // or a transport-synthesized StreamLost/error indicating the stream dropped.
        let handled = if failure.is_some() || resp.error.is_some() {
            subscriptions.lose(id)
        } else {
            subscriptions.close(id)
        };
        if !handled {
            tracing::debug!(id = ?resp.id, "response for unknown/duplicate request id (dropped)");
        }
        return;
    };
    let outcome = response_to_outcome(resp, failure);
    // The caller may have timed out and dropped the receiver — that's fine.
    let _ = waiter.reply.send(outcome);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(tx: oneshot::Sender<Result<Value, ClientError>>) -> PendingEntry {
        PendingEntry {
            reply: tx,
            deadline: None,
            timeout: None,
            paused_since: None,
        }
    }

    fn waiting(
        id: i64,
    ) -> (
        Arc<PendingTable>,
        oneshot::Receiver<Result<Value, ClientError>>,
    ) {
        let pending: Arc<PendingTable> = Arc::default();
        let (tx, rx) = oneshot::channel();
        pending.insert(RequestId::Number(id), entry(tx));
        (pending, rx)
    }

    /// A server request the transport attributes pauses only its own call's
    /// timeout; one nothing attributes may be anyone's, so it pauses all.
    #[test]
    fn only_the_calls_a_server_request_belongs_to_wait_on_the_client() {
        let mut answering = Answering::default();
        answering.by_request.insert(RequestId::Number(1), 1);
        assert!(answering.pauses(&RequestId::Number(1)));
        assert!(!answering.pauses(&RequestId::Number(2)));
        answering.unattributed = 1;
        assert!(answering.pauses(&RequestId::Number(2)));
    }

    /// `1` echoed back as `"1"` still answers request 1.
    #[test]
    fn a_numeric_id_echoed_as_a_string_answers_its_request() {
        let (pending, mut rx) = waiting(1);
        let resp = JsonRpcResponse::success(RequestId::String("1".into()), json!({ "ok": true }));
        complete_pending(resp, &pending, &SubscriptionRoutes::default(), None, None);
        assert_eq!(rx.try_recv().unwrap().unwrap(), json!({ "ok": true }));
    }

    /// An id-less error answers the only request outstanding when it was
    /// the last frame written, and none of several.
    #[test]
    fn an_id_less_error_answers_the_only_request_in_flight() {
        let error = || JsonRpcError {
            code: turbomcp_core::codes::INVALID_REQUEST,
            message: "unreadable".into(),
            data: None,
        };
        let one = RequestId::Number(1);
        // After some other frame (a reply of ours), it may be about that.
        let (pending, mut rx) = waiting(1);
        complete_pending(
            JsonRpcResponse::error_without_id(error()),
            &pending,
            &SubscriptionRoutes::default(),
            None,
            None,
        );
        assert!(rx.try_recv().is_err());
        complete_pending(
            JsonRpcResponse::error_without_id(error()),
            &pending,
            &SubscriptionRoutes::default(),
            None,
            Some(&one),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), Err(ClientError::Rpc(e)) if e.code == turbomcp_core::codes::INVALID_REQUEST)
        );

        let (pending, mut first) = waiting(1);
        let (tx, mut second) = oneshot::channel();
        pending.insert(RequestId::Number(2), entry(tx));
        complete_pending(
            JsonRpcResponse::error_without_id(error()),
            &pending,
            &SubscriptionRoutes::default(),
            None,
            Some(&RequestId::Number(2)),
        );
        assert!(first.try_recv().is_err() && second.try_recv().is_err());
        assert_eq!(pending.len(), 2);
    }

    /// The two carve-outs are MUST NOTs, and neither is reachable from an
    /// integration test: the handshake completes before a caller holds a client
    /// to abandon it with, and a task-augmented call is answered promptly with
    /// a handle rather than left in flight.
    #[test]
    fn the_handshake_is_never_cancelled() {
        assert!(!cancellable(request::INITIALIZE, None));
        assert!(!cancellable(request::DISCOVER, None));
    }

    #[test]
    fn a_task_augmented_request_defers_to_tasks_cancel() {
        let augmented = json!({ "name": "slow", "task": { "ttl": 1000 } });
        assert!(!cancellable("tools/call", Some(&augmented)));
    }

    /// A cancellation that finds the outbound queue full still goes out
    /// after the request it cancels, and arrives while other callers keep
    /// the queue full.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancellation_behind_a_full_queue_never_overtakes_its_request() {
        use turbomcp_core::JsonRpcRequest;
        let (mut server, client) = turbomcp_service::memory::pair();
        let conn = Connection::connect_with_cache(
            client,
            (Duration::from_secs(30), Duration::from_secs(30)),
            ClientHandlers::default(),
            None,
            None,
            None,
        );
        let request =
            |id: i64| JsonRpcMessage::Request(JsonRpcRequest::new(id, "tools/list", None));

        // Nothing reads the server end, so the in-memory pipe and then the
        // client's queue fill.
        let mut queued = 0_i64;
        while conn
            .inner
            .outbound
            .try_send(Frame::new(request(queued + 1), Extensions::new()))
            .is_ok()
        {
            queued += 1;
        }
        let cancelled: Vec<i64> = (queued - 20..=queued).collect();
        for id in &cancelled {
            conn.cancel_on_wire(&RequestId::Number(*id), "abandoned");
        }
        // Steady traffic behind them.
        let busy = {
            let conn = conn.clone();
            tokio::spawn(async move {
                for id in 0..200 {
                    let _ = conn.send_message(request(1_000_000 + id)).await;
                }
            })
        };

        let mut sent = std::collections::HashSet::new();
        let mut seen_cancels = 0;
        while seen_cancels < cancelled.len() {
            let frame = tokio::time::timeout(Duration::from_secs(10), server.recv())
                .await
                .expect("every cancellation arrives")
                .unwrap()
                .unwrap();
            match frame {
                JsonRpcMessage::Request(r) => {
                    sent.insert(r.id);
                }
                JsonRpcMessage::Notification(n) => {
                    let id = n.params.as_ref().unwrap()["requestId"].as_i64().unwrap();
                    assert!(
                        sent.contains(&RequestId::Number(id)),
                        "the cancellation of {id} overtook its request"
                    );
                    seen_cancels += 1;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        busy.abort();
    }

    #[test]
    fn an_ordinary_request_is_cancellable() {
        assert!(cancellable("tools/list", None));
        // A draft task is server-initiated, so a `tools/call` with no `task`
        // field is exactly the case where the notification is all we have.
        assert!(cancellable("tools/call", Some(&json!({ "name": "slow" }))));
        // Including the task methods themselves.
        assert!(cancellable("tasks/get", Some(&json!({ "taskId": "t1" }))));
    }

    #[tokio::test]
    async fn unsent_task_augmented_request_forgets_immediately() {
        let (_server, client) = turbomcp_service::memory::pair();
        let conn = Connection::connect_with_cache(
            client,
            (Duration::from_secs(30), Duration::from_secs(30)),
            ClientHandlers::default(),
            None,
            None,
            None,
        );
        let id = RequestId::Number(42);
        let (tx, rx) = oneshot::channel();
        conn.inner.pending.insert(id.clone(), entry(tx));
        let guard = AbandonGuard {
            conn: &conn,
            id: id.clone(),
            reason: Some("abandoned before send"),
            notify: false,
            sent: false,
            registered_pending: true,
            reply: Some(rx),
            task_augmented: true,
        };
        drop(guard);
        assert!(
            !conn.inner.pending.map.lock().contains_key(&id),
            "unsent task-augmented request must be removed from pending synchronously"
        );
    }

    #[test]
    fn has_inbound_id_checks_replay_queue() {
        let mut dispatch = Dispatch::new(
            &ClientHandlers::default(),
            false,
            turbomcp_core::CancellationToken::new(),
        );
        let id = RequestId::Number(7);
        assert!(!dispatch.has_inbound_id(&id));
        dispatch.replay.push_back((
            JsonRpcRequest::new(id.clone(), "sampling/createMessage", None),
            None,
        ));
        assert!(dispatch.has_inbound_id(&id));
    }

    /// On `2026-07-28`, ALL server-to-client requests (including `ping`) are
    /// rejected with `METHOD_NOT_FOUND` on stdio/WS and silently dropped
    /// (`None`) on Streamable HTTP.
    #[test]
    fn route_inbound_rejects_all_server_requests_including_ping_on_2026_07_28() {
        let (tx, _rx) = mpsc::channel(4);
        let (inbound_tx, _inbound_rx) = watch::channel(Answering::default());
        let state = SessionState {
            pending: Arc::default(),
            handler: ClientHandlers::default(),
            weak_out: tx.downgrade(),
            cache: None,
            negotiated: Arc::new(Mutex::new(ProtocolVersion::V2026_07_28)),
            progress: Arc::default(),
            subscriptions: Arc::default(),
            inbound: inbound_tx,
            input: Arc::default(),
            tools_generation: Arc::default(),
            input_timeout: DEFAULT_INPUT_TIMEOUT,
            observer: None,
            network: None,
            settled: Arc::new(AtomicBool::new(true)),
        };

        // Non-HTTP (stdio/WS): every server request including `ping` gets METHOD_NOT_FOUND.
        let mut stdio_dispatch = Dispatch::new(
            &ClientHandlers::default(),
            false,
            turbomcp_core::CancellationToken::new(),
        );
        for method in [
            request::PING,
            request::ROOTS_LIST,
            request::SAMPLING_CREATE_MESSAGE,
            request::ELICITATION_CREATE,
        ] {
            let reply = route_inbound(
                JsonRpcMessage::Request(JsonRpcRequest::new(1, method, None)),
                None,
                None,
                &state,
                &mut stdio_dispatch,
            );
            let Some(JsonRpcMessage::Response(resp)) = reply else {
                panic!("expected error response for {method}");
            };
            let err = resp.error.expect("error body");
            assert_eq!(err.code, turbomcp_core::codes::METHOD_NOT_FOUND, "{method}");
        }

        // Streamable HTTP on 2026-07-28: client MUST NOT send JSON-RPC responses (`None`).
        let mut http_dispatch = Dispatch::new(
            &ClientHandlers::default(),
            true,
            turbomcp_core::CancellationToken::new(),
        );
        for method in [request::PING, request::ELICITATION_CREATE] {
            let reply = route_inbound(
                JsonRpcMessage::Request(JsonRpcRequest::new(1, method, None)),
                None,
                None,
                &state,
                &mut http_dispatch,
            );
            assert!(reply.is_none(), "HTTP 2026-07-28 must drop {method}");
        }
    }

    /// Coarse actor-driven deadline sweep expires a >=1s request cleanly and
    /// emits `notifications/cancelled` on the wire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coarse_deadline_sweep_times_out_and_cancels_on_wire() {
        let (mut server, client) = turbomcp_service::memory::pair();
        let conn = Connection::with_timeout(client, Duration::from_secs(1));
        let started = Instant::now();
        let err = conn
            .request("tools/list", None)
            .await
            .expect_err("silent server must time out");
        assert!(matches!(err, ClientError::Timeout), "{err:?}");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(950) && elapsed < Duration::from_secs(2),
            "coarse timeout elapsed {elapsed:?}"
        );

        let first = tokio::time::timeout(Duration::from_secs(2), server.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let JsonRpcMessage::Request(req) = first else {
            panic!("expected request first, got {first:?}");
        };
        let second = tokio::time::timeout(Duration::from_secs(2), server.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let JsonRpcMessage::Notification(note) = second else {
            panic!("expected cancellation notification, got {second:?}");
        };
        assert_eq!(note.method, notification::CANCELLED);
        assert_eq!(
            note.params.as_ref().and_then(|p| p.get("requestId")),
            Some(&json!(req.id))
        );
    }

    /// The `ClientTransport` / `DirectRequest` seam executes concurrent
    /// requests directly on caller tasks while falling back to the actor when
    /// `try_send_direct` returns `None`, preserving actor notifications and
    /// `TransportFailure` mapping.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_request_seam_runs_concurrently_and_falls_back_to_actor() {
        struct MockDirect {
            barrier: Arc<tokio::sync::Barrier>,
            direct_calls: Arc<AtomicUsize>,
        }

        impl DirectRequest for MockDirect {
            fn supports_direct_requests(&self) -> bool {
                true
            }

            fn try_send_direct<'a>(
                &'a self,
                request: &'a JsonRpcRequest,
                _facts: &'a Extensions,
            ) -> Option<DirectRequestFuture<'a>> {
                if request.method == "direct/barrier" {
                    let id = request.id.clone();
                    let barrier = Arc::clone(&self.barrier);
                    let calls = Arc::clone(&self.direct_calls);
                    return Some(Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        barrier.wait().await;
                        Ok((
                            JsonRpcResponse::success(id, json!({ "direct": true })),
                            Extensions::new(),
                        ))
                    }));
                }
                if request.method == "direct/http503" {
                    let id = request.id.clone();
                    return Some(Box::pin(async move {
                        let mut facts = Extensions::new();
                        facts.insert(turbomcp_service::TransportFailure::Http(
                            turbomcp_service::HttpFailure::new(503, "unavailable"),
                        ));
                        Ok((
                            JsonRpcResponse::error(
                                id,
                                JsonRpcError {
                                    code: turbomcp_core::codes::INTERNAL_ERROR,
                                    message: "unavailable".into(),
                                    data: None,
                                },
                            ),
                            facts,
                        ))
                    }));
                }
                None
            }
        }

        let (mut server, client) = turbomcp_service::memory::pair();
        let direct = Arc::new(MockDirect {
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            direct_calls: Arc::new(AtomicUsize::new(0)),
        });
        let conn = Connection::connect_with_direct(
            client,
            Duration::from_secs(5),
            Arc::clone(&direct) as Arc<dyn DirectRequest>,
        );

        // Two concurrent direct calls synchronize on a 2-party barrier —
        // proves they execute concurrently on caller tasks without actor serialization.
        let (a, b) = tokio::join!(
            conn.request("direct/barrier", None),
            conn.request("direct/barrier", None),
        );
        assert_eq!(a.unwrap(), json!({ "direct": true }));
        assert_eq!(b.unwrap(), json!({ "direct": true }));
        assert_eq!(direct.direct_calls.load(Ordering::SeqCst), 2);

        // TransportFailure attached to a direct response surfaces cleanly.
        let err = conn.request("direct/http503", None).await.unwrap_err();
        assert!(
            matches!(err, ClientError::Http(ref f) if f.status == 503),
            "{err:?}"
        );

        // Returning `None` from `try_send_direct` falls back cleanly to the actor.
        let server_task = tokio::spawn(async move {
            let msg = server.recv().await.unwrap().unwrap();
            let JsonRpcMessage::Request(req) = msg else {
                panic!("expected fallback request");
            };
            assert_eq!(req.method, "actor/fallback");
            server
                .send(JsonRpcMessage::Response(JsonRpcResponse::success(
                    req.id,
                    json!({ "via": "actor" }),
                )))
                .await
                .unwrap();
        });
        let fallback = conn.request("actor/fallback", None).await.unwrap();
        assert_eq!(fallback, json!({ "via": "actor" }));
        server_task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_request_routes_progress_bearing_calls_through_actor() {
        struct AlwaysDirect {
            direct_calls: Arc<AtomicUsize>,
        }

        impl DirectRequest for AlwaysDirect {
            fn supports_direct_requests(&self) -> bool {
                true
            }

            fn try_send_direct<'a>(
                &'a self,
                request: &'a JsonRpcRequest,
                _facts: &'a Extensions,
            ) -> Option<DirectRequestFuture<'a>> {
                let id = request.id.clone();
                let calls = Arc::clone(&self.direct_calls);
                Some(Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok((
                        JsonRpcResponse::success(id, json!({ "direct": true })),
                        Extensions::new(),
                    ))
                }))
            }
        }

        let (mut server, client) = turbomcp_service::memory::pair();
        let direct = Arc::new(AlwaysDirect {
            direct_calls: Arc::new(AtomicUsize::new(0)),
        });
        let conn = Connection::connect_with_direct(
            client,
            Duration::from_secs(5),
            Arc::clone(&direct) as Arc<dyn DirectRequest>,
        );
        let reports = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let reg = conn.progress_routes().register(Some(Arc::new(move |p| {
            sink.lock().push((p.progress, p.total));
        })));
        let token = reg.token.clone();

        let server_task = tokio::spawn(async move {
            let msg = server.recv().await.unwrap().unwrap();
            let JsonRpcMessage::Request(req) = msg else {
                panic!("expected tools/call request");
            };
            assert_eq!(req.method, "tools/call");
            for progress in [1.0, 2.0, 3.0] {
                server
                    .send(JsonRpcMessage::Notification(
                        turbomcp_core::JsonRpcNotification::new(
                            "notifications/progress",
                            Some(json!({
                                "progressToken": token,
                                "progress": progress,
                                "total": 3.0,
                            })),
                        ),
                    ))
                    .await
                    .unwrap();
            }
            server
                .send(JsonRpcMessage::Response(JsonRpcResponse::success(
                    req.id,
                    json!({ "ok": true }),
                )))
                .await
                .unwrap();
        });

        let result = conn
            .request_with(
                "tools/call",
                Some(json!({ "_meta": { "progressToken": reg.token } })),
                Extensions::new(),
            )
            .await
            .unwrap();
        drop(reg);
        server_task.await.unwrap();

        assert_eq!(result, json!({ "ok": true }));
        assert_eq!(direct.direct_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *reports.lock(),
            [(1.0, Some(3.0)), (2.0, Some(3.0)), (3.0, Some(3.0))]
        );
    }
}
