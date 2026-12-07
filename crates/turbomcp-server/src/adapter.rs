//! [`LegacySessionAdapter`]: the per-connection session bridge for
//! single-client transports (stdio, TCP, …).
//!
//! HTTP carries the legacy session in the `Mcp-Session-Id` header, so the HTTP
//! runner does its own routing. A byte-pipe transport has no headers — the
//! *connection* is the session. This adapter wraps the dispatcher and supplies
//! what the pipe can't say in-band:
//!
//! 1. On `initialize`, a session id is minted and attached; once the inner
//!    service answers successfully, the connection is marked legacy.
//! 2. Subsequent messages that don't carry their own protocol version (a
//!    modern client states it per request) are stamped with the session's
//!    *negotiated* version, and carry its [`SessionId`]. Which version comes
//!    from the handshake — a `2025-06-18` client must not have its requests
//!    stamped `2025-11-25`, or it would be answered in a wire shape it does
//!    not know.
//!
//! The adapter is itself an `McpService`, so it slots into `serve`/
//! `serve_stdio` wherever a bare dispatcher would.
//!
//! The session id travels in the request's extensions, so a client can't name
//! someone else's session: there is nothing in the message to forge.
//!
//! An adapter the server runtime builds also ends the session when the
//! connection does (the last clone dropping). Before, nothing did: every
//! stdio or WebSocket connection that ever completed a handshake left its
//! session and subscription routes behind until the store's LRU evicted them,
//! live sessions included.

use std::future::poll_fn;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use serde_json::json;
use tokio::sync::watch;
use tower::Service;
use turbomcp_core::{JsonRpcMessage, McpRequest, ProtocolVersion, SessionId, meta};
use turbomcp_protocol::{methods, version};
use turbomcp_service::spi::ConnectionFailed;
use turbomcp_service::{ProtocolError, SessionEndReason};
use uuid::Uuid;

use crate::dispatcher::SessionEnd;

/// Wraps an inner `Service<McpRequest>` (normally the
/// [`VersionDispatcher`](crate::VersionDispatcher)) with per-connection legacy
/// session tracking. Construct one adapter per connection; clones share the
/// connection's session state.
pub struct LegacySessionAdapter<S> {
    inner: S,
    /// The connection's session, `Some(_)` once an `initialize` on it
    /// succeeded. Shared by every clone; ended when the last one drops.
    session: Arc<ConnectionSession>,
    /// The last link of the queue behind an unanswered `initialize`: set by
    /// the `initialize` (its sender drops once the outcome is committed) and
    /// then by each message parked behind it (its sender drops once that
    /// message has been called). A message that finds it unsettled waits on
    /// it, so the queue is released one message at a time, in arrival order.
    handshake: Arc<Mutex<Option<watch::Receiver<()>>>>,
}

impl<S> core::fmt::Debug for LegacySessionAdapter<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LegacySessionAdapter")
            .field("handshaken", &self.session.session.lock().is_some())
            .finish_non_exhaustive()
    }
}

/// A connection's session slot, and what ends the session with it.
#[derive(Default)]
struct ConnectionSession {
    session: Mutex<Option<Session>>,
    end: Option<SessionEnd>,
    /// The driver's word on whether the connection failed, from the first
    /// message that carries it.
    failed: OnceLock<ConnectionFailed>,
}

impl ConnectionSession {
    fn lock(&self) -> parking_lot::MutexGuard<'_, Option<Session>> {
        self.session.lock()
    }

    /// Make `session` the connection's, ending any it replaces (a client that
    /// runs `initialize` twice on one connection).
    fn commit(&self, session: Session) {
        let replaced = self.lock().replace(session);
        if let (Some(end), Some(old)) = (&self.end, replaced) {
            end.clone().end(old.id, SessionEndReason::Closed);
        }
    }

    /// Remember the driver's flag for whether the connection failed.
    fn watch_for_failure(&self, request: &McpRequest) {
        if self.failed.get().is_none()
            && let Some(failed) = request.extensions.get::<ConnectionFailed>()
        {
            let _ = self.failed.set(failed.clone());
        }
    }
}

impl Drop for ConnectionSession {
    fn drop(&mut self) {
        let session = self.session.get_mut().take();
        if let (Some(end), Some(session)) = (self.end.take(), session) {
            let reason = if self.failed.get().is_some_and(ConnectionFailed::is_set) {
                SessionEndReason::Failed
            } else {
                SessionEndReason::Closed
            };
            end.end(session.id, reason);
        }
    }
}

/// Ends a tentative session if an `initialize` future is dropped (cancelled)
/// before committing the session to [`ConnectionSession`].
struct TentativeSession {
    id: Option<String>,
    end: Option<SessionEnd>,
}

impl TentativeSession {
    fn commit(&mut self) -> String {
        self.id.take().unwrap_or_default()
    }
}

impl Drop for TentativeSession {
    fn drop(&mut self) {
        if let (Some(end), Some(id)) = (self.end.take(), self.id.take()) {
            end.end(id, SessionEndReason::Closed);
        }
    }
}

/// What a completed handshake established for this connection.
#[derive(Clone)]
struct Session {
    id: String,
    /// The version `initialize` settled on — stamped onto every later
    /// version-less message so dispatch answers in the right wire shape.
    version: ProtocolVersion,
}

impl<S> LegacySessionAdapter<S> {
    /// Wrap `inner` with fresh (not-yet-initialized) connection state.
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            session: Arc::new(ConnectionSession::default()),
            handshake: Arc::new(Mutex::new(None)),
        }
    }

    /// Wrap `inner` for one connection whose session `end` tears down once
    /// the connection is gone.
    pub(crate) fn ending_with(inner: S, end: SessionEnd) -> Self {
        Self {
            inner,
            session: Arc::new(ConnectionSession {
                session: Mutex::new(None),
                end: Some(end),
                failed: OnceLock::new(),
            }),
            handshake: Arc::new(Mutex::new(None)),
        }
    }

    /// Join the queue behind an unanswered handshake, if there is one: the
    /// turn to wait for (the handshake's, or the message ahead's), and this
    /// message's own, to drop once it has been called.
    fn queue_behind_handshake(&self) -> Option<(watch::Receiver<()>, watch::Sender<()>)> {
        let mut gate = self.handshake.lock();
        match gate.as_ref() {
            // `Err` means the sender dropped: the queue has drained.
            Some(rx) if rx.has_changed().is_ok() => {
                let ahead = rx.clone();
                let (turn, behind) = watch::channel(());
                *gate = Some(behind);
                Some((ahead, turn))
            }
            _ => {
                *gate = None;
                None
            }
        }
    }
}

/// Stamp a version-less message with the connection's session, if it has one:
/// the negotiated version into `_meta` (where the dispatcher reads a
/// request's version), the session id into the request's extensions.
fn stamp(session: &ConnectionSession, request: &mut McpRequest) {
    let session = session.lock().clone();
    let Some(session) = session else { return };
    let msg = &mut request.message;
    let params = match &*msg {
        JsonRpcMessage::Request(r) => r.params.as_ref(),
        JsonRpcMessage::Notification(n) => n.params.as_ref(),
        JsonRpcMessage::Response(_) => None,
    };
    // A modern stateless client sharing the pipe keeps working: a request
    // stating a stateless revision is left alone. One stating a stateful
    // revision still belongs to this session, which then refuses it if the
    // revision isn't the one it negotiated; without the session id it was
    // answered "not initialized", which is not what was wrong.
    match version::request_protocol_version(params) {
        None => {
            meta::set_request_meta(
                msg,
                meta::keys::PROTOCOL_VERSION,
                json!(session.version.as_str()),
            );
            request.extensions.insert(SessionId::new(session.id));
        }
        Some(stated) if stated.is_stateful() => {
            request.extensions.insert(SessionId::new(session.id));
        }
        Some(_) => {}
    }
}

impl<S: Clone> Clone for LegacySessionAdapter<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            session: Arc::clone(&self.session),
            handshake: Arc::clone(&self.handshake),
        }
    }
}

impl<S> Service<McpRequest> for LegacySessionAdapter<S>
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut msg: McpRequest) -> Self::Future {
        self.session.watch_for_failure(&msg);
        let is_initialize = matches!(
            &msg.message,
            JsonRpcMessage::Request(r) if r.method == methods::request::INITIALIZE
        );
        if is_initialize {
            // Mint the connection's session id now; commit it only once the
            // handshake actually succeeds, so a malformed initialize doesn't
            // flip the connection into legacy mode. If a prior `initialize` is
            // already in flight, wait for it so the two handshakes serialize
            // and neither leaks a session.
            let candidate = Uuid::new_v4().to_string();
            msg.extensions.insert(SessionId::new(candidate.as_str()));
            let session = Arc::clone(&self.session);
            let prior = {
                let mut gate = self.handshake.lock();
                let prev = gate.as_ref().filter(|rx| rx.has_changed().is_ok()).cloned();
                let (done, waiters) = watch::channel(());
                *gate = Some(waiters);
                (prev, done)
            };
            let (mut prior_rx, done) = prior;
            let mut tentative = TentativeSession {
                id: Some(candidate),
                end: session.end.clone(),
            };
            if prior_rx.is_none() {
                let fut = self.inner.call(msg);
                return Box::pin(async move {
                    // Dropped on every way out, after the outcome is committed.
                    let _done = done;
                    let out = fut.await?;
                    if let Some(JsonRpcMessage::Response(resp)) = &out
                        && !resp.is_error()
                    {
                        let version = resp
                            .result
                            .as_ref()
                            .and_then(|r| r.get("protocolVersion"))
                            .and_then(serde_json::Value::as_str)
                            .map_or(ProtocolVersion::V2025_11_25, ProtocolVersion::from_wire);
                        session.commit(Session {
                            id: tentative.commit(),
                            version,
                        });
                    }
                    Ok(out)
                });
            }
            let mut inner = self.inner.clone();
            return Box::pin(async move {
                let _done = done;
                if let Some(rx) = prior_rx.as_mut() {
                    let _ = rx.changed().await;
                }
                poll_fn(|cx| inner.poll_ready(cx)).await?;
                let out = inner.call(msg).await?;
                if let Some(JsonRpcMessage::Response(resp)) = &out
                    && !resp.is_error()
                {
                    let version = resp
                        .result
                        .as_ref()
                        .and_then(|r| r.get("protocolVersion"))
                        .and_then(serde_json::Value::as_str)
                        .map_or(ProtocolVersion::V2025_11_25, ProtocolVersion::from_wire);
                    session.commit(Session {
                        id: tentative.commit(),
                        version,
                    });
                }
                Ok(out)
            });
        }

        // A message pipelined behind an `initialize` that hasn't been
        // answered yet (`printf '%s\n' "$init" "$list" | server` does exactly
        // this) waits for it, then takes the session it established. Drivers
        // call in arrival order, so reading the session now would find none.
        // It also waits for the message queued ahead of it to be called, so
        // the queue reaches the inner service in the order it arrived: a
        // cancellation can't overtake the call it cancels.
        if let Some((mut ahead, turn)) = self.queue_behind_handshake() {
            let session = Arc::clone(&self.session);
            let mut inner = self.inner.clone();
            return Box::pin(async move {
                let _ = ahead.changed().await; // `Err` once it settles
                stamp(&session, &mut msg);
                poll_fn(|cx| inner.poll_ready(cx)).await?;
                let call = inner.call(msg);
                // The next message's turn: this one is with the inner service.
                drop(turn);
                call.await
            });
        }
        stamp(&self.session, &mut msg);
        Box::pin(self.inner.call(msg))
    }
}
