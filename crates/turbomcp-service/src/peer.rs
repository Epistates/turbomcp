//! [`Peer`] — where server-initiated messages to one connection go.
//!
//! A transport's writer is the only thing allowed to write its wire, so
//! everything else that needs to reach the client (subscription notifications,
//! progress, logs, inline elicitation) goes through a handle to that writer's
//! queue. The transport attaches a [`Peer`] to every request it hands the
//! service, and whatever outlives the request (a subscription, a task) keeps
//! the handle.
//!
//! A `Peer` holds its queue *weakly*: the transport owns the strong sender for
//! as long as the connection is open, and a `Peer` whose connection has gone
//! simply reports [`Delivery::Closed`]. So a subscription left behind by a
//! departed client can neither keep its connection alive nor write to a
//! stranger, and the transport's shutdown drain isn't held open by one.
//!
//! This replaces a process-global table keyed by connection-id strings, which
//! every connection of every server in the process shared: any code holding an
//! id could write to that connection, and tests collided on hard-coded ids.
//!
//! [`SessionStreams`] is the one piece of shared lookup left: a stateful
//! Streamable HTTP session's standalone `GET` stream can be opened (and
//! reopened) after the request that subscribed, so a publish has to find the
//! session's *current* stream. The HTTP transport owns one registry per
//! endpoint and attaches it to that endpoint's requests.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use serde_json::Value;
use tokio::sync::mpsc;
use turbomcp_core::{
    CancellationToken, ConnectionId, JsonRpcMessage, McpError, ProtocolVersion, RequestId,
};

use crate::NetworkFacts;
use crate::observe::{PeerObserver, PeerScope, Watch};

static NEXT_PEER_HANDLE: AtomicU64 = AtomicU64::new(1);

fn next_peer_handle() -> u64 {
    NEXT_PEER_HANDLE.fetch_add(1, Ordering::Relaxed)
}

/// A handle to one connection's (or one response stream's) ordered outbound
/// queue. Cheap to clone; never keeps the connection open.
#[derive(Clone)]
pub struct Peer {
    id: ConnectionId,
    tx: mpsc::WeakSender<JsonRpcMessage>,
    /// Who watches what goes out through this handle.
    watch: Option<Arc<Watch>>,
    /// Monotonic identity token assigned on construction and observer updates
    /// so hot paths can detect unchanged handles in O(1).
    handle_id: u64,
}

impl core::fmt::Debug for Peer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Peer")
            .field("id", &self.id)
            .field("open", &self.is_open())
            .finish()
    }
}

/// The connection behind a [`Peer`] is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the connection is closed")]
pub struct PeerClosed;

/// How handing a broadcast message to one connection went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delivery {
    /// Queued on the connection's writer.
    Queued,
    /// The connection's queue is full: it has stopped reading. The message
    /// was dropped for this connection only.
    Dropped,
    /// The connection is gone.
    Closed,
}

impl Peer {
    /// A handle to `tx`'s queue, for the connection `id`. The caller keeps
    /// `tx`: the queue stays open for exactly as long as it does.
    #[must_use]
    pub fn new(id: impl Into<ConnectionId>, tx: &mpsc::Sender<JsonRpcMessage>) -> Self {
        Self {
            id: id.into(),
            tx: tx.downgrade(),
            watch: None,
            handle_id: next_peer_handle(),
        }
    }

    /// This handle, reporting what goes out through it to `observer` as
    /// well as to any observer already attached: telemetry's view of what a
    /// server sends its client. `network` and `version` describe the
    /// connection to the observers (the first observer's stay).
    #[must_use]
    pub fn observed_by(
        mut self,
        observer: Arc<dyn PeerObserver>,
        network: Option<NetworkFacts>,
        version: Option<ProtocolVersion>,
    ) -> Self {
        self.watch = Some(Watch::adding(
            self.watch.as_ref(),
            observer,
            network,
            version,
        ));
        self.handle_id = next_peer_handle();
        self
    }

    /// Whether `self` and `other` were cloned from the same underlying handle
    /// (same connection queue and observer chain).
    #[must_use]
    pub fn same_handle(&self, other: &Self) -> bool {
        self.handle_id == other.handle_id
    }

    /// Start the observers on a request (with its `id`) or notification for
    /// `method` about to go out through this handle, merging their `_meta`
    /// entries into `params`. `None` when nothing watches. A notification
    /// sent through the handle is watched without this; a request, which
    /// ends when its answer arrives, is watched by whoever awaits it.
    pub fn observe(
        &self,
        id: Option<&RequestId>,
        method: &str,
        params: &mut Option<Value>,
    ) -> Option<Box<dyn PeerScope>> {
        Some(self.watch.as_ref()?.start(id, method, params))
    }

    /// The connection this handle writes to.
    #[must_use]
    pub fn id(&self) -> &ConnectionId {
        &self.id
    }

    /// Whether the connection is still open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.tx.upgrade().is_some_and(|tx| !tx.is_closed())
    }

    /// Send a message that belongs to one of this connection's requests (a
    /// reply, progress, a log line, an inline request), waiting for queue
    /// space: for a request's own connection, waiting is the backpressure.
    ///
    /// # Errors
    /// [`PeerClosed`] when the connection has gone.
    pub async fn send(&self, mut msg: JsonRpcMessage) -> Result<(), PeerClosed> {
        let scope = watch_notification(self.watch.as_ref(), &mut msg);
        let sent = match self.tx.upgrade() {
            Some(tx) => tx.send(msg).await.map_err(|_| PeerClosed),
            None => Err(PeerClosed),
        };
        ended(
            scope,
            if sent.is_ok() {
                Delivery::Queued
            } else {
                Delivery::Closed
            },
        );
        sent
    }

    /// Reserve room for one message, waiting for it as [`send`](Self::send)
    /// does, so it can be queued later without waiting: under a lock, where
    /// it has to land in the same step as something else.
    ///
    /// # Errors
    /// [`PeerClosed`] when the connection has gone.
    pub async fn reserve(&self) -> Result<Reserved, PeerClosed> {
        let tx = self.tx.upgrade().ok_or(PeerClosed)?;
        tx.reserve_owned()
            .await
            .map(|permit| Reserved {
                permit,
                watch: self.watch.clone(),
            })
            .map_err(|_| PeerClosed)
    }

    /// Hand a broadcast notification over without waiting.
    ///
    /// A fan-out that awaited each writer in turn let one connection that
    /// stopped reading stall delivery to every other one, and park the task
    /// that published. Broadcast notifications (`*/list_changed`,
    /// `resources/updated`, task status) are "something changed, look again"
    /// hints, and a reader that far behind already has one queued, so a full
    /// queue drops the message for this connection instead.
    pub fn offer(&self, msg: JsonRpcMessage) -> Delivery {
        match self.offer_or_return(msg) {
            Ok(d) => d,
            // Dropping it ends its observers' scope as dropped.
            Err(_unsent) => Delivery::Dropped,
        }
    }

    /// Like [`offer`](Self::offer), but a message the full queue has no room
    /// for comes back as [`Unsent`], for a caller that must not lose it to
    /// retry with [`send_unsent`](Self::send_unsent). Its observers see one
    /// message whichever way it goes, ending with what finally happened to
    /// it.
    ///
    /// # Errors
    /// The message as [`Unsent`] when the connection's queue is full.
    pub fn offer_or_return(&self, mut msg: JsonRpcMessage) -> Result<Delivery, Unsent> {
        let scope = watch_notification(self.watch.as_ref(), &mut msg);
        let Some(tx) = self.tx.upgrade() else {
            ended(scope, Delivery::Closed);
            return Ok(Delivery::Closed);
        };
        match tx.try_send(msg) {
            Ok(()) => {
                ended(scope, Delivery::Queued);
                Ok(Delivery::Queued)
            }
            Err(mpsc::error::TrySendError::Full(unsent)) => {
                tracing::warn!(
                    connection = %self.id,
                    "connection is not reading its stream; its queue had no room for a broadcast notification"
                );
                Err(Unsent {
                    msg: Box::new(unsent),
                    scope: Pending(scope),
                })
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                ended(scope, Delivery::Closed);
                Ok(Delivery::Closed)
            }
        }
    }

    /// Send a message [`offer_or_return`](Self::offer_or_return) handed
    /// back, waiting for queue space as [`send`](Self::send) does. Its
    /// observers' scope, opened when it was offered, ends here: queued, or
    /// closed. If this future is dropped first (a caller's timeout), the
    /// message ends as dropped.
    ///
    /// # Errors
    /// [`PeerClosed`] when the connection has gone.
    pub async fn send_unsent(&self, unsent: Unsent) -> Result<(), PeerClosed> {
        let Unsent { msg, scope } = unsent;
        let sent = match self.tx.upgrade() {
            Some(tx) => tx.send(*msg).await.map_err(|_| PeerClosed),
            None => Err(PeerClosed),
        };
        scope.end(if sent.is_ok() {
            Delivery::Queued
        } else {
            Delivery::Closed
        });
        sent
    }
}

/// A broadcast notification [`Peer::offer_or_return`] could not queue. Retry
/// it with [`Peer::send_unsent`]; dropping it drops the message, and its
/// observers see it end as dropped.
pub struct Unsent {
    msg: Box<JsonRpcMessage>,
    scope: Pending,
}

impl Unsent {
    /// The message, as it will be sent (with its observers' `_meta`).
    #[must_use]
    pub fn message(&self) -> &JsonRpcMessage {
        &self.msg
    }
}

impl core::fmt::Debug for Unsent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Unsent")
            .field("message", &self.msg)
            .finish_non_exhaustive()
    }
}

/// An offered notification's observer scope, still open while it waits for
/// a retry. One that never gets an outcome ends as dropped.
struct Pending(Option<Box<dyn PeerScope>>);

impl Pending {
    fn end(mut self, delivery: Delivery) {
        ended(self.0.take(), delivery);
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        ended(self.0.take(), Delivery::Dropped);
    }
}

/// The observers' scope for `msg` if it is a notification and someone
/// watches (their `_meta` entries merged in).
fn watch_notification(
    watch: Option<&Arc<Watch>>,
    msg: &mut JsonRpcMessage,
) -> Option<Box<dyn PeerScope>> {
    let (Some(watch), JsonRpcMessage::Notification(note)) = (watch, msg) else {
        return None;
    };
    Some(watch.start(None, &note.method, &mut note.params))
}

/// End a watched notification by how handing it over went.
fn ended(scope: Option<Box<dyn PeerScope>>, delivery: Delivery) {
    let Some(scope) = scope else { return };
    match delivery {
        Delivery::Queued => scope.finish(Ok(&Value::Null)),
        Delivery::Dropped => scope.finish(Err(&McpError::transport(
            "the connection is not reading its stream; dropped",
        ))),
        Delivery::Closed => scope.finish(Err(&McpError::transport("the connection is closed"))),
    }
}

/// Room for one message on a [`Peer`]'s queue, from [`Peer::reserve`].
/// Holding it keeps the connection's queue open, so use it promptly.
#[derive(Debug)]
pub struct Reserved {
    permit: mpsc::OwnedPermit<JsonRpcMessage>,
    watch: Option<Arc<Watch>>,
}

impl Reserved {
    /// Queue `msg` in the reserved slot. Never waits.
    pub fn send(self, mut msg: JsonRpcMessage) {
        let scope = watch_notification(self.watch.as_ref(), &mut msg);
        self.permit.send(msg);
        ended(scope, Delivery::Queued);
    }
}

/// Each stateful HTTP session's current standalone `GET` stream.
///
/// One stream per session also enforces the spec's "MUST NOT broadcast the
/// same message across multiple streams": a newer `GET` replaces the older
/// registration, and the older stream is told to end. Clones share the
/// registry.
#[derive(Clone, Default)]
pub struct SessionStreams {
    streams: Arc<Mutex<HashMap<String, Registered>>>,
    /// Who watches what goes out through the streams this handle hands out.
    watch: Option<Arc<Watch>>,
}

struct Registered {
    peer: Peer,
    close: CancellationToken,
}

impl core::fmt::Debug for SessionStreams {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SessionStreams")
            .field("sessions", &self.lock().len())
            .finish()
    }
}

impl SessionStreams {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `self` and `other` reference the same underlying stream registry
    /// and observer chain.
    #[must_use]
    pub fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.streams, &other.streams)
            && match (&self.watch, &other.watch) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    /// Make `peer` the stream for `session` until the guard drops. `close` is
    /// the stream's own end signal: it fires when a newer `GET` replaces this
    /// one or the session is [closed](Self::close), and the transport ends
    /// the stream on it. Any earlier stream's `close` fires now.
    ///
    /// Ending the replaced stream matters because the registry is not what
    /// keeps a stream open: its response body is. A superseded stream the
    /// registry forgot kept its connection (and its keep-alives) for as long
    /// as the client held it.
    #[must_use = "dropping the guard immediately unregisters the stream"]
    pub fn register(
        &self,
        session: impl Into<String>,
        peer: Peer,
        close: CancellationToken,
    ) -> StreamGuard {
        let session = session.into();
        let id = peer.id().clone();
        let old = self
            .lock()
            .insert(session.clone(), Registered { peer, close });
        if let Some(old) = old {
            old.close.cancel();
        }
        StreamGuard {
            streams: self.clone(),
            session,
            id,
        }
    }

    /// The session's current stream, if one is open.
    #[must_use]
    pub fn get(&self, session: &str) -> Option<Peer> {
        let mut peer = self
            .lock()
            .get(session)
            .map(|r| &r.peer)
            .filter(|p| p.is_open())
            .cloned()?;
        if self.watch.is_some() {
            peer.watch.clone_from(&self.watch);
        }
        Some(peer)
    }

    /// This registry, handing out streams that report what goes out
    /// through them to `observer` (see [`Peer::observed_by`]). Clones still
    /// share the registry.
    #[must_use]
    pub fn observed_by(
        mut self,
        observer: Arc<dyn PeerObserver>,
        network: Option<NetworkFacts>,
        version: Option<ProtocolVersion>,
    ) -> Self {
        self.watch = Some(Watch::adding(
            self.watch.as_ref(),
            observer,
            network,
            version,
        ));
        self
    }

    /// End `session`'s stream, if it has one: the session is over (the client
    /// deleted it, or it expired), and a stream left open would hold its
    /// connection with nothing ever to deliver.
    pub fn close(&self, session: &str) {
        let old = self.lock().remove(session);
        if let Some(old) = old {
            old.close.cancel();
        }
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, HashMap<String, Registered>> {
        self.streams.lock()
    }
}

/// Unregisters its stream when dropped, and only its own: a reconnecting
/// `GET` stream replaces the previous one, and the old guard dropping a moment
/// later must not remove the new one (it used to, leaving a live stream the
/// server could no longer write to).
#[derive(Debug)]
pub struct StreamGuard {
    streams: SessionStreams,
    session: String,
    id: ConnectionId,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let mut streams = self.streams.lock();
        if streams
            .get(&self.session)
            .is_some_and(|r| r.peer.id() == &self.id)
        {
            streams.remove(&self.session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbomcp_core::JsonRpcNotification;

    fn note() -> JsonRpcMessage {
        JsonRpcNotification::new("ping", None).into()
    }

    /// A peer never keeps its connection's queue open: once the owner drops
    /// the sender, the peer reports closed, and the receiver sees the end.
    #[tokio::test]
    async fn a_peer_does_not_outlive_its_connection() {
        let (tx, mut rx) = mpsc::channel(4);
        let peer = Peer::new("conn-1", &tx);
        assert!(peer.is_open());
        peer.send(note()).await.expect("open");
        assert!(rx.recv().await.is_some());

        drop(tx);
        assert!(!peer.is_open());
        assert_eq!(peer.offer(note()), Delivery::Closed);
        assert_eq!(peer.send(note()).await, Err(PeerClosed));
        assert!(rx.recv().await.is_none(), "the queue closed with its owner");
    }

    #[test]
    fn a_full_queue_drops_a_broadcast_for_that_connection_only() {
        let (tx, _rx) = mpsc::channel(1);
        let peer = Peer::new("slow", &tx);
        assert_eq!(peer.offer(note()), Delivery::Queued);
        assert_eq!(peer.offer(note()), Delivery::Dropped);
    }

    /// A reconnecting stream replaces the old one, and the old guard dropping
    /// afterwards leaves the new one registered.
    #[test]
    fn a_replaced_stream_survives_the_old_guards_drop() {
        let streams = SessionStreams::new();
        let (first_tx, _first_rx) = mpsc::channel(1);
        let (second_tx, mut second_rx) = mpsc::channel(1);
        let first_close = CancellationToken::new();
        let first = streams.register("s-1", Peer::new("get-1", &first_tx), first_close.clone());
        let _second = streams.register(
            "s-1",
            Peer::new("get-2", &second_tx),
            CancellationToken::new(),
        );
        assert!(
            first_close.is_cancelled(),
            "the replaced stream is told to end"
        );
        drop(first);

        let current = streams.get("s-1").expect("the reconnected stream");
        assert_eq!(current.id().as_str(), "get-2");
        assert_eq!(current.offer(note()), Delivery::Queued);
        assert!(second_rx.try_recv().is_ok());
    }

    #[test]
    fn a_closed_stream_is_not_returned() {
        let streams = SessionStreams::new();
        let (tx, _rx) = mpsc::channel(1);
        let _guard = streams.register("s-2", Peer::new("get", &tx), CancellationToken::new());
        drop(tx);
        assert!(streams.get("s-2").is_none());
    }

    /// A session that ends takes its stream with it.
    #[test]
    fn closing_a_session_ends_its_stream() {
        let streams = SessionStreams::new();
        let (tx, _rx) = mpsc::channel(1);
        let close = CancellationToken::new();
        let _guard = streams.register("s-3", Peer::new("get", &tx), close.clone());
        streams.close("s-3");
        assert!(close.is_cancelled());
        assert!(streams.get("s-3").is_none());
        streams.close("s-3");
    }

    /// Records each message an observed peer sends and how it ended, and
    /// stamps `_meta` with its name.
    struct Recorder(Arc<Mutex<Vec<String>>>, &'static str);

    struct Recorded(Arc<Mutex<Vec<String>>>, String);

    impl PeerObserver for Recorder {
        fn start(&self, request: &crate::OutboundRequest<'_>) -> Box<dyn PeerScope> {
            let what = format!(
                "{} {} {}",
                self.1,
                request.method,
                request.network.map_or("-", |n| n.transport)
            );
            self.0.lock().push(format!("start {what}"));
            Box::new(Recorded(self.0.clone(), what))
        }
    }

    impl PeerScope for Recorded {
        fn meta(&self) -> serde_json::Map<String, Value> {
            let mut meta = serde_json::Map::new();
            meta.insert("by".into(), Value::String(self.1.clone()));
            meta
        }

        fn finish(self: Box<Self>, outcome: Result<&Value, &McpError>) {
            let how = if outcome.is_ok() { "ok" } else { "failed" };
            self.0.lock().push(format!("end {} {how}", self.1));
        }
    }

    /// Every way a notification leaves an observed peer reaches every
    /// observer, its `_meta` carries what the first one added, and a
    /// request is the caller's to watch.
    #[tokio::test]
    async fn an_observed_peer_reports_what_it_sends() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = mpsc::channel(1);
        let peer = Peer::new("conn", &tx)
            .observed_by(
                Arc::new(Recorder(seen.clone(), "a")),
                Some(NetworkFacts::pipe()),
                None,
            )
            .observed_by(Arc::new(Recorder(seen.clone(), "b")), None, None);

        peer.send(note()).await.expect("open");
        let JsonRpcMessage::Notification(sent) = rx.recv().await.unwrap() else {
            panic!("a notification")
        };
        assert_eq!(sent.params.unwrap()["_meta"]["by"], "a ping pipe");
        peer.reserve().await.unwrap().send(note());
        rx.recv().await.unwrap();
        assert_eq!(peer.offer(note()), Delivery::Queued);
        assert_eq!(peer.offer(note()), Delivery::Dropped);
        rx.recv().await.unwrap();
        // A response isn't watched; a request is watched by its sender.
        peer.send(turbomcp_core::JsonRpcResponse::success(1, Value::Null).into())
            .await
            .unwrap();
        let mut params = None;
        let scope = peer
            .observe(Some(&RequestId::from(7)), "roots/list", &mut params)
            .expect("watched");
        assert_eq!(params.unwrap()["_meta"]["by"], "a roots/list pipe");
        scope.finish(Ok(&Value::Null));
        drop(tx);
        assert_eq!(peer.send(note()).await, Err(PeerClosed));

        let pairs = |end: &str| {
            [
                format!("end a ping pipe {end}"),
                format!("end b ping pipe {end}"),
            ]
        };
        let seen = seen.lock().clone();
        let count = |event: &String| seen.iter().filter(|s| *s == event).count();
        // Sent, reserved, offered: three ended well; dropped and closed, two not.
        for event in pairs("ok") {
            assert_eq!(count(&event), 3, "{seen:#?}");
        }
        for event in pairs("failed") {
            assert_eq!(count(&event), 2, "{seen:#?}");
        }
        assert_eq!(
            count(&"end a roots/list pipe ok".to_owned()),
            1,
            "{seen:#?}"
        );
        assert!(!seen.iter().any(|s| s.contains("(response)")), "{seen:#?}");
        assert_eq!(seen.len(), 2 * 2 * 6, "{seen:#?}");
    }

    /// A notification handed back by a full queue is one message to its
    /// observers: nothing ends when it is handed back, and it ends once,
    /// with what finally happened to it.
    #[tokio::test]
    async fn a_returned_notification_ends_once_with_its_final_outcome() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = mpsc::channel(1);
        let peer =
            Peer::new("conn", &tx).observed_by(Arc::new(Recorder(seen.clone(), "a")), None, None);
        // One notification handed back by a full queue, the queue emptied.
        let full = |peer: &Peer, rx: &mut mpsc::Receiver<JsonRpcMessage>| {
            assert_eq!(peer.offer(note()), Delivery::Queued);
            let unsent = peer.offer_or_return(note()).expect_err("the queue is full");
            rx.try_recv().expect("the first one");
            unsent
        };

        // Retried and queued: one span, ending well.
        let unsent = full(&peer, &mut rx);
        assert_eq!(unsent.message().method(), Some("ping"));
        peer.send_unsent(unsent).await.expect("open");
        let JsonRpcMessage::Notification(sent) = rx.recv().await.unwrap() else {
            panic!("a notification")
        };
        assert_eq!(sent.params.unwrap()["_meta"]["by"], "a ping -");
        // Given up on: it ends as dropped.
        drop(full(&peer, &mut rx));
        // Retried, but the retry gave up waiting: dropped too.
        let unsent = full(&peer, &mut rx);
        assert_eq!(peer.offer(note()), Delivery::Queued);
        let retry = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            peer.send_unsent(unsent),
        );
        assert!(retry.await.is_err(), "the queue stayed full");
        rx.try_recv().unwrap();
        // Retried after the connection closed.
        let unsent = full(&peer, &mut rx);
        drop(tx);
        drop(rx);
        assert_eq!(peer.send_unsent(unsent).await, Err(PeerClosed));

        let seen = seen.lock().clone();
        let starts = seen.iter().filter(|s| s.starts_with("start")).count();
        let ends = seen.iter().filter(|s| s.starts_with("end")).count();
        assert_eq!(starts, ends, "{seen:#?}");
        // Five offered and queued, and the retried one: six ended well; the
        // dropped, the timed-out and the closed: three not.
        let ok = seen.iter().filter(|s| *s == "end a ping - ok").count();
        let failed = seen.iter().filter(|s| *s == "end a ping - failed").count();
        assert_eq!((ok, failed), (6, 3), "{seen:#?}");
    }

    /// A stream handed out by an observed registry is observed.
    #[tokio::test]
    async fn an_observed_registry_hands_out_observed_streams() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let streams = SessionStreams::new();
        let (tx, mut rx) = mpsc::channel(1);
        let _guard = streams.register("s", Peer::new("get", &tx), CancellationToken::new());
        let observed =
            streams
                .clone()
                .observed_by(Arc::new(Recorder(seen.clone(), "a")), None, None);
        observed.get("s").unwrap().send(note()).await.unwrap();
        rx.recv().await.unwrap();
        streams.get("s").unwrap().send(note()).await.unwrap();
        rx.recv().await.unwrap();
        assert_eq!(*seen.lock(), ["start a ping -", "end a ping - ok"]);
    }
}
