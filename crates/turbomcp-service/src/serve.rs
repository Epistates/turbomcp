//! The transport ↔ service driver loop.
//!
//! [`serve`] reads frames from a [`Transport`], runs each through an
//! [`McpService`] (the dispatcher, wrapped in whatever middleware), and writes
//! back any response. Notifications (service returns `None`) produce no write.
//!
//! ## Concurrency model (the single-writer-actor)
//!
//! A slow handler must not head-of-line-block the reader, and outbound frames
//! must never interleave on the wire. The driver therefore separates the two
//! halves:
//!
//! - **Reader / dispatch:** the reader calls a *cloned* service for each
//!   inbound frame, in arrival order, and spawns the returned future, so N
//!   requests are in flight concurrently while the service still sees them in
//!   the order they came. A service that is not ready (a saturated
//!   concurrency limit, a rate limit) holds the reader: the frame waits on
//!   the reader, nothing more is read until the service is ready, and
//!   outbound frames keep flowing meanwhile.
//! - **Writer actor:** every task funnels its response through a single
//!   `mpsc` channel, and one arm of the [`tokio::select!`] loop is the sole
//!   writer to the transport — frames are serialized, never interleaved. Each
//!   request carries a [`Peer`] onto that channel, so server-initiated
//!   messages (notifications, inline requests) share the same ordered writer.
//!
//! **Admission** uses separate bounded application and control budgets. Excess
//! application requests are rejected; responses and cancellation can still
//! progress when every application slot is occupied. A full control budget
//! pauses the reader until a control message finishes rather than ending the
//! connection: control messages are the ones that free capacity.
//!
//! **Graceful shutdown**: firing the configured
//! [`CancellationToken`] stops the reader, then in-flight handlers are given
//! `drain_timeout` to finish and flush their replies before the transport is
//! closed; stragglers past the deadline are aborted. A write already going
//! when the token fires finishes inside the same deadline.
//!
//! ## What the driver attaches
//!
//! Every request goes to the service as an [`McpRequest`] carrying this
//! connection's [`ConnectionId`] (one per `serve` call), its [`Peer`], and the
//! connection's authenticated [`Identity`] when the transport established one.
//! They travel beside the message, not in it, so nothing a client sends can
//! assert them.

use std::future::poll_fn;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use turbomcp_core::CancellationToken;
use turbomcp_core::{ConnectionId, Identity, JsonRpcMessage, McpRequest, RequestId};

use crate::panic::catch_handler_panic;
use crate::{McpService, Peer, ProtocolError, Transport};

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

/// Fired once a request's reply is in its connection's outbound queue.
///
/// The serve loop attaches one to every request. On a pipe the queue is the
/// order the peer reads in, so work that must not speak before the reply
/// has (a `2025-11-25` task, whose `CreateTaskResult` is what tells the
/// client the task exists) waits on it: a task's first elicitation used to
/// overtake its `CreateTaskResult`, and the client could not tell whose it
/// was. Transports whose replies travel apart from other messages (HTTP)
/// attach none.
#[derive(Clone, Debug, Default)]
pub struct ReplyQueued(Arc<ReplyQueuedState>);

#[derive(Debug, Default)]
struct ReplyQueuedState {
    done: AtomicBool,
    notify: tokio::sync::Notify,
}

impl ReplyQueued {
    /// Resolves once the reply is queued (at once if it already is).
    pub async fn queued(&self) {
        if self.0.done.load(AtomicOrdering::Acquire) {
            return;
        }
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.0.done.load(AtomicOrdering::Acquire) {
            return;
        }
        notified.await;
    }

    fn mark(&self) {
        if !self.0.done.swap(true, AtomicOrdering::Release) {
            self.0.notify.notify_waiters();
        }
    }
}

/// Tuning for the [`serve_with`] driver. Start from
/// [`ServeConfig::new`] (or `default()`) and set what differs with the
/// `with_*` methods: the type grows, and a struct literal would break when
/// it does.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ServeConfig {
    /// Maximum concurrently in-flight application handlers; excess requests fail.
    /// A handler still running after its request was cancelled or timed out
    /// counts until it ends. Doubles as the outbound channel capacity.
    /// Default: 1024.
    pub max_in_flight: usize,
    /// Maximum concurrently in-flight control messages (notifications, and
    /// responses to the server's own requests). When it is reached, reading
    /// pauses until one finishes. Default: 64.
    pub max_control_in_flight: usize,
    /// On shutdown, how long in-flight handlers have to finish and flush before
    /// they are aborted. It bounds the whole shutdown, counted from when the
    /// token fires: a write already going then gets until the same deadline,
    /// however much of `write_timeout` it has left. Default: 30s.
    pub drain_timeout: Duration,
    /// After the peer closes its end (EOF), how long in-flight handlers keep
    /// running before their cancellation fires. A script that writes its
    /// requests and closes stdin still reads the answers, so EOF alone is not
    /// "nobody is listening"; a handler still going after this is told to
    /// stop, so the server exits promptly instead of at the drain deadline.
    /// Default: 2s.
    pub eof_grace: Duration,
    /// How long one outbound frame may wait on the transport before the peer
    /// is treated as gone (it stopped reading). Default: 30s.
    pub write_timeout: Duration,
    /// Fire to begin graceful shutdown. Default: a token that is never fired
    /// (the driver runs until the peer closes the stream).
    pub shutdown: CancellationToken,
    /// The connection's authenticated principal, attached to every request.
    /// Set by transports that authenticate at connection time (e.g. a
    /// WebSocket bearer check at the upgrade); `None` leaves requests
    /// anonymous. Default: `None`.
    pub identity: Option<Identity>,
    /// The bearer token the connection authenticated with, attached to every
    /// request beside its identity when the authenticator retains tokens
    /// ([`SubjectToken`](crate::SubjectToken)). Default: `None`.
    pub subject_token: Option<crate::SubjectToken>,
    /// The scope hierarchy the connection's authenticator declared
    /// ([`HttpAuthenticator::scope_rules`](crate::HttpAuthenticator::scope_rules)),
    /// attached to every request beside its identity. Default: `None`.
    pub scope_rules: Option<turbomcp_core::ScopeRules>,
    /// Whether [`serve_with`] returns only once every handler it started has
    /// ended, the ones still running after their request was cancelled or
    /// timed out included (cooperative cancellation lets one run on through
    /// the server's grace). A transport that counts connections against a
    /// limit sets it, so a closed connection holds its place while its work
    /// runs on: otherwise a client could start slow calls, close, connect
    /// again, and run more at once than the limit allows. Default: `false`,
    /// so a stdio server exits as soon as its peer has gone.
    pub await_handlers: bool,
}

impl ServeConfig {
    /// The defaults (see each field).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`max_in_flight`](Self::max_in_flight).
    #[must_use]
    pub fn with_max_in_flight(mut self, max: usize) -> Self {
        self.max_in_flight = max;
        self
    }

    /// Set [`max_control_in_flight`](Self::max_control_in_flight).
    #[must_use]
    pub fn with_max_control_in_flight(mut self, max: usize) -> Self {
        self.max_control_in_flight = max;
        self
    }

    /// Set [`drain_timeout`](Self::drain_timeout).
    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Set [`eof_grace`](Self::eof_grace).
    #[must_use]
    pub fn with_eof_grace(mut self, grace: Duration) -> Self {
        self.eof_grace = grace;
        self
    }

    /// Set [`write_timeout`](Self::write_timeout).
    #[must_use]
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Set [`shutdown`](Self::shutdown): firing it begins graceful shutdown.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// Set [`identity`](Self::identity), the connection's principal.
    #[must_use]
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Set [`subject_token`](Self::subject_token).
    #[must_use]
    pub fn with_subject_token(mut self, token: crate::SubjectToken) -> Self {
        self.subject_token = Some(token);
        self
    }

    /// Set [`scope_rules`](Self::scope_rules).
    #[must_use]
    pub fn with_scope_rules(mut self, rules: turbomcp_core::ScopeRules) -> Self {
        self.scope_rules = Some(rules);
        self
    }

    /// Set [`await_handlers`](Self::await_handlers).
    #[must_use]
    pub fn with_await_handlers(mut self, await_handlers: bool) -> Self {
        self.await_handlers = await_handlers;
        self
    }
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            max_in_flight: 1024,
            max_control_in_flight: 64,
            drain_timeout: Duration::from_secs(30),
            eof_grace: Duration::from_secs(2),
            write_timeout: Duration::from_secs(30),
            shutdown: CancellationToken::new(),
            identity: None,
            subject_token: None,
            scope_rules: None,
            await_handlers: false,
        }
    }
}

/// Drive `service` from `transport` until the peer closes the stream, with the
/// default [`ServeConfig`].
///
/// Returns `Ok(())` on a clean end-of-stream. A transport failure becomes
/// [`ProtocolError::Transport`]. Neither a service error nor a malformed frame
/// is fatal: each is answered with a JSON-RPC error and reading continues, so
/// one bad request can't tear down the connection.
///
/// # Errors
/// Propagates transport I/O failures and the service's readiness error, if any.
pub async fn serve<T, S>(transport: T, service: S) -> Result<(), ProtocolError>
where
    T: Transport,
    S: McpService + Clone,
    S::Future: Send + 'static,
{
    serve_with(transport, service, ServeConfig::default()).await
}

/// Drive `service` from `transport` with explicit [`ServeConfig`].
///
/// # Errors
/// Propagates transport I/O failures and the service's readiness error, if any.
///
/// # Panics
/// Never: the control budget is never closed while the driver runs.
pub async fn serve_with<T, S>(
    transport: T,
    service: S,
    config: ServeConfig,
) -> Result<(), ProtocolError>
where
    T: Transport,
    S: McpService + Clone,
    S::Future: Send + 'static,
{
    serve_connection(transport, service, config, next_connection_id()).await
}

/// A connection id unique in this process. It never leaves the process, so
/// a counter beats a uuid.
pub(crate) fn next_connection_id() -> ConnectionId {
    static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
    ConnectionId::new(format!(
        "conn-{}",
        NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed)
    ))
}

/// [`serve_with`], as the connection `connection_id`: what a runner that
/// needs to name the connection afterwards (to close its subscriptions)
/// calls.
pub(crate) async fn serve_connection<T, S>(
    mut transport: T,
    service: S,
    config: ServeConfig,
    connection_id: ConnectionId,
) -> Result<(), ProtocolError>
where
    T: Transport,
    S: McpService + Clone,
    S::Future: Send + 'static,
{
    let ServeConfig {
        max_in_flight,
        max_control_in_flight,
        drain_timeout,
        eof_grace,
        write_timeout,
        shutdown,
        identity,
        subject_token,
        scope_rules,
        await_handlers,
    } = config;
    // What a semaphore can hold, and at most `u32::MAX`, so `await_handlers`
    // can take every permit back at once: `usize::MAX` reads as no limit.
    let capacity = crate::budget::drainable_capacity(max_in_flight.max(1)) as usize;
    let network = transport.capabilities().network;

    let (tx, mut rx) = mpsc::channel::<JsonRpcMessage>(capacity);
    // Server-initiated messages (subscription pushes, inline requests) ride the
    // same single-writer actor through this handle. It holds the queue weakly:
    // `tx` below is what keeps it open, and dropping `tx` is what closes it.
    let peer = Peer::new(connection_id.clone(), &tx);
    let limiter = Arc::new(Semaphore::new(capacity));
    // Fired at EOF: see `ConnectionClosed`.
    let closed = turbomcp_core::CancellationToken::new();
    // Set if the connection ends in failure: see `ConnectionFailed`.
    let failed = crate::session_observer::ConnectionFailed::default();
    // Immutable facts are shared across frames. Admission and reply tracking
    // stay private to each request through Extensions' copy-on-write map.
    let mut connection_facts = turbomcp_core::Extensions::new()
        .with(connection_id)
        .with(peer)
        .with(turbomcp_core::ConnectionClosed(closed.clone()))
        .with(failed.clone());
    if let Some(identity) = identity {
        connection_facts.insert(identity);
    }
    if let Some(token) = subject_token {
        connection_facts.insert(token);
    }
    if let Some(rules) = scope_rules {
        connection_facts.insert(rules);
    }
    if let Some(network) = network {
        connection_facts.insert(network);
    }
    let mut eof = false;
    let controls = Arc::new(Semaphore::new(
        max_control_in_flight.clamp(1, Semaphore::MAX_PERMITS),
    ));
    let mut handlers: JoinSet<()> = JoinSet::new();
    // Each inbound frame clones `svc`, polls it to readiness and calls it on
    // the reader, so the service sees frames in arrival order. A clone that
    // is not ready yet is parked below, and the reader stops reading until it
    // is: later frames can't overtake it.
    let svc = service;
    // The frame waiting for its service to be ready: see `Parked`.
    let mut parked: Option<Parked<S>> = None;

    // Invalid frames this peer has sent, for the log (see below).
    let mut invalid_frames = 0u64;
    // Buffered reader-synthesized error replies (`-32700`, `-32600`, capacity
    // refusals) when `tx` is temporarily full: keeps healthy in-flight work
    // alive instead of tearing down the connection, while bounding memory and
    // pausing `transport.recv()` once full.
    const MAX_PENDING_REPLIES: usize = 64;
    let mut pending_replies: std::collections::VecDeque<JsonRpcMessage> =
        std::collections::VecDeque::new();
    // A control message waiting for a control permit: parked outside `recv` so
    // the outer `select!` keeps draining `rx` (preventing single-writer actor
    // deadlock when handlers hold control permits across `out_tx.send`).
    let mut pending_control: Option<JsonRpcMessage> = None;

    // Spawn the handler for a call already made on the reader.
    macro_rules! spawn_call {
        ($call:expr, $frame:expr) => {{
            let call: BoxFuture<'static, Result<Option<JsonRpcMessage>, ProtocolError>> = $call;
            let Frame {
                reply_id,
                admission,
                queued,
            } = $frame;
            let out_tx = tx.clone();
            handlers.spawn(async move {
                // Given back when this ends, unless the handler took it.
                let _slot = admission.release_on_drop();
                // Marked on every path, so nothing waits forever.
                let _queued = MarkOnDrop(queued);
                match catch_handler_panic(reply_id.clone(), call).await {
                    Ok(Some(reply)) => {
                        let _ = out_tx.send(reply).await;
                    }
                    Ok(None) => {} // notification: no reply
                    // "The Server MUST reply with a Response, except for in
                    // the case of Notifications": a service error is still an
                    // answer.
                    Err(e) => {
                        tracing::warn!(error = %e, "rpc handler failed");
                        if let Some(id) = reply_id {
                            let _ = out_tx.send(e.into_response(id).into()).await;
                        }
                    }
                }
            });
        }};
    }

    macro_rules! dispatch_frame {
        ($msg:expr, $permit:expr) => {{
            let msg: JsonRpcMessage = $msg;
            // The request carries its place under the in-flight limit: a
            // handler that runs on past its request (cooperatively
            // cancelled, or answered by the server's call timeout) takes it
            // and holds it until it ends.
            let admission = crate::admission::Admission::new($permit);
            // Kept for the error and panic paths: a request whose handler fails
            // or unwinds is still owed a response.
            let reply_id = match &msg {
                JsonRpcMessage::Request(r) => Some(r.id.clone()),
                _ => None,
            };
            let queued = ReplyQueued::default();
            let mut request = McpRequest::new(msg);
            request.extensions = connection_facts.clone();
            request.extensions.insert(queued.clone());
            request.extensions.insert(admission.clone());
            let frame = Frame {
                reply_id,
                admission,
                queued,
            };
            // `call` runs here, on the reader, so the service sees frames in
            // arrival order and a cancellation can't overtake the request it
            // cancels. A service that isn't ready parks the frame instead.
            let mut ready = svc.clone();
            let mut readiness = poll_fn(|cx| poll_ready_caught(&mut ready, cx));
            match (&mut readiness).now_or_never() {
                Some(readiness) => {
                    let call = call_caught(&mut ready, request, readiness, frame.reply_id.clone());
                    spawn_call!(call, frame);
                }
                None => {
                    parked = Some(Parked {
                        service: ready,
                        request,
                        frame,
                    });
                }
            }
        }};
    }

    // Set when shutdown fires during a write: the drain's deadline, counted
    // from then rather than from when the write ends.
    let mut shutdown_deadline: Option<Instant> = None;
    // Set when that deadline cut the write short: the stream may end in part
    // of a frame, so nothing more is written to it.
    let mut cut_mid_write = false;
    let result = 'drive: loop {
        // Flush any buffered reader-synthesized error replies into `tx` when
        // space opens up.
        while let Some(front) = pending_replies.pop_front() {
            if let Err(mpsc::error::TrySendError::Full(back)) = tx.try_send(front) {
                pending_replies.push_front(back);
                break;
            }
        }
        // Unbiased on purpose. Polling outbound first let a handler that
        // emits notifications faster than the peer reads keep this branch
        // winning, so the reader never ran and the peer's
        // `notifications/cancelled` for that very handler sat unread.
        tokio::select! {
            // Writes stay ordered: this is the only branch that writes. Drain
            // a small bounded batch of already-ready frames so the transport
            // writer can coalesce concurrent replies without starving `recv`.
            Some(out) = rx.recv() => {
                const WRITE_BATCH: usize = 16;
                let mut next_out = Some(out);
                for _ in 0..WRITE_BATCH {
                    let out = match next_out.take() {
                        Some(out) => out,
                        None => match rx.try_recv() {
                            Ok(next) => next,
                            Err(_) => break,
                        },
                    };
                    // Fast-path poll once before arming `timeout` and `select!`:
                    // uncontended pipe/channel sends complete immediately on the
                    // first poll without touching Tokio's runtime timer wheel.
                    let send = transport.send(out);
                    tokio::pin!(send);
                    let written = if let Some(res) = send.as_mut().now_or_never() {
                        Ok(res)
                    } else {
                        let write = tokio::time::timeout(write_timeout, send);
                        tokio::pin!(write);
                        tokio::select! {
                            biased;
                            written = &mut write => written,
                            // Shutdown fired with this write still going (or about to
                            // start: the select above is unbiased). The write goes on,
                            // so its reply isn't lost, but `drain_timeout` bounds the
                            // whole shutdown, so it gets until the drain's deadline.
                            () = shutdown.cancelled() => {
                                let deadline = Instant::now() + drain_timeout;
                                shutdown_deadline = Some(deadline);
                                match tokio::time::timeout_at(deadline, &mut write).await {
                                    Ok(written) => written,
                                    // Out of time mid-write: a clean end, as it is
                                    // when a write sticks during the drain.
                                    Err(_) => {
                                        cut_mid_write = true;
                                        break 'drive Ok(());
                                    }
                                }
                            }
                        }
                    };
                    match written {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => break 'drive Err(ProtocolError::Transport(e.to_string())),
                        Err(_) => break 'drive Err(ProtocolError::Transport("write deadline exceeded".into())),
                    }
                    if shutdown_deadline.is_some() {
                        break 'drive Ok(());
                    }
                }
            }
            // Reap finished handlers in a bounded batch so the JoinSet can't
            // grow unbounded or steal turns from I/O under bursts.
            Some(_joined) = handlers.join_next(), if !handlers.is_empty() => {
                for _ in 0..64 {
                    if handlers.try_join_next().is_none() {
                        break;
                    }
                }
            }
            // Call the parked frame once its service is ready, then read on.
            readiness = poll_fn(|cx| match parked.as_mut() {
                Some(held) => poll_ready_caught(&mut held.service, cx),
                None => Poll::Pending,
            }), if parked.is_some() => {
                if let Some(Parked { mut service, request, frame }) = parked.take() {
                    let call = call_caught(&mut service, request, readiness, frame.reply_id.clone());
                    spawn_call!(call, frame);
                }
            }
            // Dispatch a parked control frame as soon as a control permit frees.
            permit = async { Arc::clone(&controls).acquire_owned().await }, if pending_control.is_some() && parked.is_none() => {
                let permit = permit.expect("the control budget is never closed");
                if let Some(msg) = pending_control.take() {
                    dispatch_frame!(msg, permit);
                }
            }
            // Begin graceful shutdown.
            () = shutdown.cancelled() => break Ok(()),
            // Read the next inbound frame (paused while a frame waits for its
            // service to be ready, a control frame waits for a permit, or
            // reader-synthesized error replies reach cap).
            frame = transport.recv(), if parked.is_none() && pending_control.is_none() && pending_replies.len() < MAX_PENDING_REPLIES => {
                match frame {
                    // One bad frame is the peer's bug, not a dead stream:
                    // answer it (unless it was a response) and read on.
                    Err(e) => match T::invalid_frame(e) {
                        Ok(bad) => {
                            invalid_frames += 1;
                            let shown: String = bad.to_string().chars().take(256).collect();
                            if invalid_frames == 1 {
                                tracing::warn!(
                                    error = ?shown,
                                    "invalid frame from peer (more on this connection log at debug)"
                                );
                            } else {
                                tracing::debug!(error = ?shown, count = invalid_frames, "invalid frame from peer");
                            }
                            if let Some(reply) = bad.response() {
                                let reply: JsonRpcMessage = reply.into();
                                if let Err(mpsc::error::TrySendError::Full(reply)) = tx.try_send(reply) {
                                    pending_replies.push_back(reply);
                                }
                            }
                        }
                        Err(e) => break Err(ProtocolError::Transport(e.to_string())),
                    },
                    Ok(None) => {
                        // Clean EOF: the peer is gone, so nothing it left in
                        // flight can be answered. Stop it now rather than
                        // after the drain deadline.
                        eof = true;
                        break Ok(());
                    }
                    Ok(Some(msg)) => {
                        // `ping` "MUST respond promptly", so it never waits on
                        // (or is refused by) the application budget a server
                        // busy with long calls has exhausted.
                        let application = matches!(&msg, JsonRpcMessage::Request(r)
                            if r.method != "ping");
                        if application {
                            match Arc::clone(&limiter).try_acquire_owned() {
                                Ok(permit) => dispatch_frame!(msg, permit),
                                Err(_) => {
                                    let JsonRpcMessage::Request(req) = msg else { unreachable!() };
                                    let reply: JsonRpcMessage = turbomcp_core::JsonRpcResponse::error(req.id,
                                        turbomcp_core::JsonRpcError { code: turbomcp_core::codes::SERVER_ERROR,
                                            message: "server at capacity".into(), data: None }).into();
                                    if let Err(mpsc::error::TrySendError::Full(reply)) = tx.try_send(reply) {
                                        pending_replies.push_back(reply);
                                    }
                                }
                            }
                        } else {
                            match Arc::clone(&controls).try_acquire_owned() {
                                Ok(permit) => dispatch_frame!(msg, permit),
                                Err(_) => {
                                    // Park outside `recv` so `rx.recv()` keeps
                                    // draining and handlers can release permits.
                                    pending_control = Some(msg);
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    // A frame still waiting for readiness when reading stopped was read, so
    // it is owed an answer: it waits among the handlers the drain gives time
    // to, and nothing is read after it now to overtake it.
    if let Some(Parked {
        mut service,
        request,
        frame,
    }) = parked.take()
    {
        let call = Box::pin(async move {
            poll_fn(|cx| service.poll_ready(cx)).await?;
            service.call(request).await
        });
        spawn_call!(call, frame);
    }

    // One way out, so `await_handlers` holds on every path.
    let ended = 'drained: {
        // A failed or timed-out framed write may have emitted a partial frame,
        // and so may one the drain's deadline cut short. Never append another
        // frame to that stream during graceful drain.
        if result.is_err() || cut_mid_write {
            handlers.abort_all();
            drop(transport);
            break 'drained result;
        }
        // At EOF the handlers get `eof_grace` to answer, then their
        // cancellation: see `eof_grace`.
        let grace = tokio::time::sleep(if eof { eof_grace } else { drain_timeout });
        tokio::pin!(grace);
        let mut graced = !eof;

        // Drain, phase 1: in-flight handlers may still emit server-initiated
        // messages (progress, inline bidi requests) through their `Peer`, so the
        // queue stays open until they finish. Keep writing
        // replies and reaping handlers until the set is empty or the deadline
        // forces an abort.
        let deadline = shutdown_deadline.unwrap_or_else(|| Instant::now() + drain_timeout);
        let drain_deadline = tokio::time::sleep_until(deadline);
        tokio::pin!(drain_deadline);
        // Set when a write didn't finish: the stream may end in part of a frame,
        // so nothing more is written to it. A write that failed is the
        // transport's failure; one the deadline cut short is the drain running
        // out of time, a clean end as it is in phase 2.
        let mut write_broken: Option<Result<(), ProtocolError>> = None;
        loop {
            if handlers.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                Some(out) = rx.recv() => {
                    match tokio::time::timeout_at(deadline, transport.send(out)).await {
                        Ok(Ok(())) => {}
                        unfinished => {
                            write_broken = Some(match unfinished {
                                Ok(Err(e)) => Err(ProtocolError::Transport(e.to_string())),
                                _ => Ok(()),
                            });
                            handlers.abort_all();
                            break;
                        }
                    }
                }
                Some(_joined) = handlers.join_next() => {}
                () = &mut grace, if !graced => {
                    graced = true;
                    closed.cancel();
                }
                () = &mut drain_deadline => {
                    handlers.abort_all();
                    break;
                }
            }
        }

        if let Some(ended) = write_broken {
            drop(transport);
            break 'drained result.and(ended);
        }

        // Drain, phase 2: drop our own sender, the only strong one (every `Peer`
        // is weak), so `rx` reports closure once the queue empties; flush what's
        // left (including any buffered reader-synthesized error replies).
        drop(connection_facts);
        drop(tx);
        let close = tokio::time::timeout_at(deadline, async {
            while let Some(out) = rx.recv().await {
                transport
                    .send(out)
                    .await
                    .map_err(|e| ProtocolError::Transport(e.to_string()))?;
            }
            while let Some(out) = pending_replies.pop_front() {
                transport
                    .send(out)
                    .await
                    .map_err(|e| ProtocolError::Transport(e.to_string()))?;
            }
            transport
                .graceful_shutdown(deadline.into_std())
                .await
                .map_err(|e| ProtocolError::Transport(e.to_string()))
        })
        .await
        .unwrap_or(Ok(()));
        match result {
            Err(e) => Err(e),
            Ok(()) => close,
        }
    };
    // A session tied to the connection ends as failed rather than closed:
    // said before the service, and the session with it, can be dropped.
    if ended.is_err() {
        failed.set();
    }
    // The connection is over, however it ended: whatever still runs for it
    // hears so (at EOF it heard already, after `eof_grace`).
    closed.cancel();
    if await_handlers {
        // The connection is closed by now: its transport was shut down or
        // dropped on every path above. The service goes first, so the
        // connection's session ends now, its tasks and routes with it, and
        // not when its last handler does; without `rx`, a handler that runs
        // on fails its sends at once. Every permit comes back once every
        // handler has ended: the ones the drain aborted as they stop, and
        // the ones running on past their request (each holds its own, and
        // the server's cancellation grace bounds them) as they end.
        drop(svc);
        drop(rx);
        drop(handlers);
        let _all = limiter.acquire_many(capacity as u32).await;
    }
    ended
}

/// What a frame's handler task needs beside the call itself.
struct Frame {
    reply_id: Option<RequestId>,
    admission: crate::admission::Admission,
    queued: ReplyQueued,
}

/// A frame read while its service was not ready. It waits on the reader,
/// which reads nothing more until the service is ready and the frame has been
/// called: frames reach the service in the order they arrived, and a peer
/// that outruns a limit is simply not read (backpressure) instead of piling
/// up waiting tasks.
struct Parked<S> {
    service: S,
    request: McpRequest,
    frame: Frame,
}

/// What polling a service for readiness came to: its own outcome, or the
/// payload of a panic inside `poll_ready`.
type Readiness = std::thread::Result<Result<(), ProtocolError>>;

/// Poll `service` for readiness, catching a panic so it never tears down the
/// connection.
fn poll_ready_caught<S: McpService>(service: &mut S, cx: &mut Context<'_>) -> Poll<Readiness> {
    match std::panic::catch_unwind(AssertUnwindSafe(|| service.poll_ready(cx))) {
        Ok(Poll::Pending) => Poll::Pending,
        Ok(Poll::Ready(ready)) => Poll::Ready(Ok(ready)),
        Err(payload) => Poll::Ready(Err(payload)),
    }
}

/// Call `service` once it is ready, on the caller's thread, and return the
/// call's future. A readiness error becomes the call's error; a panic in
/// `poll_ready` or `call` becomes the request's `-32603` answer.
fn call_caught<S>(
    service: &mut S,
    request: McpRequest,
    readiness: Readiness,
    reply_id: Option<RequestId>,
) -> BoxFuture<'static, Result<Option<JsonRpcMessage>, ProtocolError>>
where
    S: McpService,
    S::Future: Send + 'static,
{
    let call = readiness.and_then(|ready| {
        std::panic::catch_unwind(AssertUnwindSafe(|| match ready {
            Ok(()) => Box::pin(service.call(request)) as BoxFuture<'static, _>,
            Err(e) => Box::pin(async move { Err(e) }),
        }))
    });
    match call {
        Ok(call) => call,
        Err(payload) => {
            let detail = crate::panic::unwind_detail(&*payload).to_owned();
            let reply = crate::panic::panic_reply(reply_id, &detail);
            Box::pin(async move { Ok(reply) })
        }
    }
}

/// Marks its [`ReplyQueued`] when dropped: after the reply is sent, or when
/// there was none to send.
struct MarkOnDrop(ReplyQueued);

impl Drop for MarkOnDrop {
    fn drop(&mut self) {
        self.0.mark();
    }
}

#[cfg(test)]
mod tests {
    use super::ReplyQueued;

    #[tokio::test]
    async fn reply_queued_resolves_before_and_after_wait() {
        let already = ReplyQueued::default();
        already.mark();
        already.queued().await;

        let pending = ReplyQueued::default();
        let waiter = pending.clone();
        let task = tokio::spawn(async move { waiter.queued().await });
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        pending.mark();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("waiter woken")
            .unwrap();
    }
}
