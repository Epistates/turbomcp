//! Resumable response streams on the session wires (`2025-06-18` /
//! `2025-11-25` §Resumability and Redelivery).
//!
//! With an [`EventStore`] configured, a request on a session answers with a
//! primed SSE stream whose events carry ids, `{stream}:{seq}`. The call runs on
//! a task of its own (a disconnect doesn't cancel it on these wires), and that
//! task numbers each message, records it in the store, and hands it to
//! whichever response is attached to the stream right now. A client that lost
//! the connection sends `GET` with `Last-Event-ID`; the endpoint attaches the
//! new response, replays what the store holds after that id, and the stream
//! carries on live until the call's response, which ends it.
//!
//! Attaching and replaying happen under the stream's lock, the same one the
//! task holds while recording and forwarding an event, so a resumed stream
//! neither misses an event nor sees one twice.
//!
//! A call that answers before anything else is on its way gets plain JSON,
//! and its client never sees a stream id. So a call's events are held until
//! a response is about to carry the id, and only then recorded: most calls
//! never touch the store at all.
//!
//! Without a store nothing here runs, and response streams carry no event
//! ids: an id is a promise of replay, and a promise the endpoint can't keep
//! turns a visible disconnect into a silent gap.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderName, HeaderValue};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use tokio::sync::mpsc;
use turbomcp_core::JsonRpcMessage;
use turbomcp_core::codec::DefaultCodec;

use super::sse::sse_event;

/// Boxed future returned by [`EventStore`] methods (keeps the trait
/// dyn-compatible, like the other HTTP seams).
pub type EventFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An [`EventStore`] could not do what was asked.
#[derive(Debug, Clone, thiserror::Error)]
#[error("event store: {0}")]
pub struct EventStoreError(pub String);

/// One recorded event of a stream.
#[derive(Debug, Clone)]
pub struct StoredEvent {
    /// Its position in the stream, from 1.
    pub seq: u64,
    /// What was sent.
    pub message: JsonRpcMessage,
}

/// Where the events of resumable response streams are kept, so a client that
/// lost its connection can be caught up. Configure one with
/// [`HttpConfig::with_event_store`](crate::HttpConfig::with_event_store);
/// [`InMemoryEventStore`] is the bundled one.
///
/// A store outside the process (Redis streams, say) keeps the events across
/// replicas, but a call that is still running lives in one process, so a
/// resume needs the same session-sticky routing the session wires need
/// anyway (see `docs/DEPLOYMENT.md`).
pub trait EventStore: Send + Sync {
    /// Record `message` as event `seq` of `stream` in `session`. Called in
    /// order, once per event, for the streams a client can resume: a call
    /// answered with plain JSON carried no event ids, so its messages never
    /// get here.
    fn append<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
        seq: u64,
        message: &'a JsonRpcMessage,
    ) -> EventFuture<'a, Result<(), EventStoreError>>;

    /// The events of `stream` with `after < seq < before`, oldest first.
    /// `Ok(None)` when the store can't answer for that range: the stream is
    /// unknown or expired, or events after `after` were dropped. The resume
    /// is then refused rather than served with a gap.
    fn replay<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
        after: u64,
        before: u64,
    ) -> EventFuture<'a, Result<Option<Vec<StoredEvent>>, EventStoreError>>;

    /// `stream` got its last event; a store may let it expire.
    fn complete<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
    ) -> EventFuture<'a, Result<(), EventStoreError>>;

    /// `session` ended: drop its streams.
    fn forget_session<'a>(
        &'a self,
        session: &'a str,
    ) -> EventFuture<'a, Result<(), EventStoreError>>;
}

struct StreamLog {
    /// Each event with its serialized size. Shared, so a replay copies
    /// pointers under the store's lock and the events themselves after it.
    events: VecDeque<(Arc<StoredEvent>, usize)>,
    /// The highest seq dropped to stay within a bound.
    dropped_through: u64,
    /// When the stream got its last event, and its place in
    /// [`Logs::finished`].
    finished: Option<(Instant, u64)>,
    /// The serialized size of `events`.
    bytes: usize,
    /// Its place in [`Logs::created`].
    created: u64,
}

impl StreamLog {
    fn new(created: u64) -> Self {
        Self {
            events: VecDeque::new(),
            dropped_through: 0,
            finished: None,
            bytes: 0,
            created,
        }
    }

    /// Drop the oldest event, returning its size.
    fn drop_oldest(&mut self) -> Option<usize> {
        let (old, size) = self.events.pop_front()?;
        self.dropped_through = old.seq;
        self.bytes -= size;
        Some(size)
    }

    fn expired(&self, retention: Duration) -> bool {
        self.finished
            .is_some_and(|(at, _)| at.elapsed() >= retention)
    }
}

/// Every stream, by session, in the order they were created, with the
/// finished ones also in the order they finished.
///
/// Those orders are what the bounds evict by, oldest first, and what
/// retention expires. Keeping them is what makes making room a lookup at the
/// front rather than a scan of every stream under the lock: a full store
/// (10,000 streams by default, which a busy session fills in about a second)
/// paid that scan on every new stream. Each is keyed by a sequence number the
/// stream keeps, so whichever way a stream leaves, [`Logs::remove`] takes it
/// out of both, and neither holds more than the streams the store does.
#[derive(Default)]
struct Logs {
    sessions: HashMap<String, HashMap<String, StreamLog>>,
    /// Every stream by the order it was created, for evicting the oldest
    /// when none has finished.
    created: BTreeMap<u64, (String, String)>,
    next_created: u64,
    /// The number of streams across every session.
    streams: usize,
    /// Finished streams by the order they finished. Completion times are
    /// read under the lock, so this order is also their time order.
    finished: BTreeMap<u64, (String, String)>,
    next_finished: u64,
    /// The serialized size of every stream's events.
    bytes: usize,
}

impl Logs {
    fn get(&self, session: &str, stream: &str) -> Option<&StreamLog> {
        self.sessions.get(session)?.get(stream)
    }

    fn get_mut(&mut self, session: &str, stream: &str) -> Option<&mut StreamLog> {
        self.sessions.get_mut(session)?.get_mut(stream)
    }

    /// Remove a stream and its accounting.
    fn remove(&mut self, session: &str, stream: &str) {
        let Some(streams) = self.sessions.get_mut(session) else {
            return;
        };
        let Some(log) = streams.remove(stream) else {
            return;
        };
        if streams.is_empty() {
            self.sessions.remove(session);
        }
        self.forget(&log);
    }

    /// Take a stream that has left `sessions` out of the counts and orders.
    fn forget(&mut self, log: &StreamLog) {
        self.streams -= 1;
        self.bytes -= log.bytes;
        self.created.remove(&log.created);
        if let Some((_, order)) = log.finished {
            self.finished.remove(&order);
        }
    }

    /// Remove the stream that finished first, if any has.
    fn remove_oldest_finished(&mut self) -> bool {
        let Some((_, (session, stream))) = self.finished.pop_first() else {
            return false;
        };
        // Popped from the order already; `remove` finds nothing left there.
        self.remove(&session, &stream);
        true
    }

    /// Remove the stream created first, if there is one.
    fn remove_oldest(&mut self) -> bool {
        let Some((_, (session, stream))) = self.created.pop_first() else {
            return false;
        };
        self.remove(&session, &stream);
        true
    }
}

/// A bounded in-process [`EventStore`].
///
/// Each stream keeps its last `events_per_stream` events (default 1,024); a
/// resume from before them is refused. A finished stream is kept for
/// `retention` (default 5 minutes), long enough for a client to come back
/// for its response. At most `max_streams` (default 10,000) are kept, and at
/// most `max_bytes` of serialized messages in all (default 64 MiB): past
/// either, finished streams go first, oldest first, then the oldest events
/// of the largest live stream. Worst-case memory is about `max_bytes`, not
/// `events_per_stream × max_streams` messages of any size.
pub struct InMemoryEventStore {
    logs: Mutex<Logs>,
    events_per_stream: usize,
    max_streams: usize,
    max_streams_per_session: usize,
    max_bytes: usize,
    retention: Duration,
}

impl core::fmt::Debug for InMemoryEventStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InMemoryEventStore")
            .field("events_per_stream", &self.events_per_stream)
            .field("max_streams", &self.max_streams)
            .field("max_streams_per_session", &self.max_streams_per_session)
            .field("max_bytes", &self.max_bytes)
            .field("retention", &self.retention)
            .finish_non_exhaustive()
    }
}

impl Default for InMemoryEventStore {
    fn default() -> Self {
        Self {
            logs: Mutex::default(),
            events_per_stream: 1024,
            max_streams: 10_000,
            max_streams_per_session: 256,
            max_bytes: 64 * 1024 * 1024,
            retention: Duration::from_secs(5 * 60),
        }
    }
}

impl InMemoryEventStore {
    /// The defaults: 1,024 events per stream, 10,000 streams, 64 MiB in all,
    /// 5 minutes' retention after a stream finishes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep at most `n` events per stream.
    #[must_use]
    pub fn with_events_per_stream(mut self, n: usize) -> Self {
        self.events_per_stream = n.max(1);
        self
    }

    /// Keep at most `n` streams.
    #[must_use]
    pub fn with_max_streams(mut self, n: usize) -> Self {
        self.max_streams = n.max(1);
        self
    }

    /// Keep at most `n` streams per session (default 256) so one session
    /// cannot evict every other session's replay history.
    #[must_use]
    pub fn with_max_streams_per_session(mut self, n: usize) -> Self {
        self.max_streams_per_session = n.max(1);
        self
    }

    /// Keep at most `bytes` of serialized messages across every stream.
    #[must_use]
    pub fn with_max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// Keep a finished stream for `retention`.
    #[must_use]
    pub fn with_retention(mut self, retention: Duration) -> Self {
        self.retention = retention;
        self
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Logs> {
        self.logs.lock()
    }

    /// Before a new stream: drop the finished streams past their retention
    /// (the oldest are at the front of the order), then the oldest finished
    /// (or, failing that, any) streams beyond the bound.
    fn make_room_for_a_stream(&self, logs: &mut Logs) {
        while let Some((_, (session, stream))) = logs.finished.first_key_value() {
            if !logs
                .get(session, stream)
                .is_some_and(|log| log.expired(self.retention))
            {
                break;
            }
            logs.remove_oldest_finished();
        }
        while logs.streams >= self.max_streams {
            // Every stream is still running: the oldest gives way.
            if !logs.remove_oldest_finished() && !logs.remove_oldest() {
                break;
            }
        }
    }

    /// Shed events until the store is within `max_bytes`: whole finished
    /// streams, oldest first, then the oldest events of the largest stream.
    fn shed_bytes(&self, logs: &mut Logs) {
        while logs.bytes > self.max_bytes {
            if logs.remove_oldest_finished() {
                continue;
            }
            let Some(largest) = logs
                .sessions
                .values_mut()
                .flat_map(HashMap::values_mut)
                .max_by_key(|log| log.bytes)
            else {
                break;
            };
            match largest.drop_oldest() {
                Some(size) => logs.bytes -= size,
                None => break,
            }
        }
    }
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_len(message: &JsonRpcMessage) -> usize {
    let mut counter = CountingWriter(0);
    if serde_json::to_writer(&mut counter, message).is_ok() {
        counter.0
    } else {
        0
    }
}

impl EventStore for InMemoryEventStore {
    fn append<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
        seq: u64,
        message: &'a JsonRpcMessage,
    ) -> EventFuture<'a, Result<(), EventStoreError>> {
        Box::pin(async move {
            // Sized before the lock with a zero-allocation counting writer:
            // serializing a large result is the costly part, and nothing about
            // it needs the store.
            let size = serialized_len(message);
            let mut logs = self.lock();
            let logs = &mut *logs;
            if logs.get(session, stream).is_none() {
                // At the session's own cap, it makes room from its own
                // streams, as the store does from all of them: the one that
                // finished first, else the oldest still running.
                if let Some(session_streams) = logs.sessions.get(session)
                    && session_streams.len() >= self.max_streams_per_session
                {
                    let victim = session_streams
                        .iter()
                        .min_by_key(|(_, log)| match log.finished {
                            Some((_, finished)) => (false, finished),
                            None => (true, log.created),
                        })
                        .map(|(s, _)| s.clone());
                    if let Some(victim) = victim {
                        logs.remove(session, &victim);
                    }
                }
                self.make_room_for_a_stream(logs);
                let created = logs.next_created;
                logs.next_created += 1;
                let mut log = StreamLog::new(created);
                // A stream's events start at 1. One that arrives here later
                // lost its log (evicted while running), and the events before
                // this one with it: a resume from among them is refused, not
                // served with a gap.
                log.dropped_through = seq.saturating_sub(1);
                // The session's key is allocated once, not with every stream.
                match logs.sessions.get_mut(session) {
                    Some(streams) => {
                        streams.insert(stream.to_owned(), log);
                    }
                    None => {
                        let streams = HashMap::from([(stream.to_owned(), log)]);
                        logs.sessions.insert(session.to_owned(), streams);
                    }
                }
                logs.created
                    .insert(created, (session.to_owned(), stream.to_owned()));
                logs.streams += 1;
            }
            let Some(log) = logs.get_mut(session, stream) else {
                unreachable!("inserted above");
            };
            if size > self.max_bytes {
                // Larger than the whole store: drop prior un-replayable events
                // and mark `dropped_through = seq` so a resume from before it
                // is refused rather than silently skipping it.
                let freed = log.bytes;
                log.events.clear();
                log.bytes = 0;
                log.dropped_through = seq;
                logs.bytes = logs.bytes.saturating_sub(freed);
                return Ok(());
            }
            log.events.push_back((
                Arc::new(StoredEvent {
                    seq,
                    message: message.clone(),
                }),
                size,
            ));
            log.bytes += size;
            let mut freed = 0;
            while log.events.len() > self.events_per_stream {
                if let Some(size) = log.drop_oldest() {
                    freed += size;
                }
            }
            logs.bytes = logs.bytes.saturating_add(size).saturating_sub(freed);
            self.shed_bytes(logs);
            Ok(())
        })
    }

    fn replay<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
        after: u64,
        before: u64,
    ) -> EventFuture<'a, Result<Option<Vec<StoredEvent>>, EventStoreError>> {
        Box::pin(async move {
            // A stream may hold 64 MiB, and copying it under the one lock
            // stalled every other stream's appends and resumes meanwhile.
            let events: Vec<Arc<StoredEvent>> = {
                let logs = self.lock();
                let Some(log) = logs.get(session, stream) else {
                    return Ok(None);
                };
                // Expired streams are dropped as new ones arrive; one past its
                // retention is gone to a resume whether or not that has happened.
                if log.expired(self.retention) {
                    return Ok(None);
                }
                if after < log.dropped_through {
                    return Ok(None);
                }
                log.events
                    .iter()
                    .map(|(event, _)| event)
                    .filter(|e| e.seq > after && e.seq < before)
                    .cloned()
                    .collect()
            };
            Ok(Some(events.into_iter().map(Arc::unwrap_or_clone).collect()))
        })
    }

    fn complete<'a>(
        &'a self,
        session: &'a str,
        stream: &'a str,
    ) -> EventFuture<'a, Result<(), EventStoreError>> {
        Box::pin(async move {
            let mut logs = self.lock();
            let logs = &mut *logs;
            let order = logs.next_finished;
            let Some(log) = logs.get_mut(session, stream) else {
                return Ok(());
            };
            if log.finished.is_none() {
                log.finished = Some((Instant::now(), order));
                logs.next_finished += 1;
                logs.finished
                    .insert(order, (session.to_owned(), stream.to_owned()));
            }
            Ok(())
        })
    }

    fn forget_session<'a>(
        &'a self,
        session: &'a str,
    ) -> EventFuture<'a, Result<(), EventStoreError>> {
        Box::pin(async move {
            let mut logs = self.lock();
            let logs = &mut *logs;
            let Some(streams) = logs.sessions.remove(session) else {
                return Ok(());
            };
            for log in streams.into_values() {
                logs.forget(&log);
            }
            Ok(())
        })
    }
}

/// An event on its way to the response attached to a stream.
pub(super) type Numbered = (u64, JsonRpcMessage);

struct Live {
    next_seq: u64,
    attached: Option<mpsc::Sender<Numbered>>,
    /// Woken when a resume replaces `attached`, so a send stalled on the
    /// replaced response gives up: the new one has the event from the store.
    replaced: Arc<tokio::sync::Notify>,
    /// The events so far, while no response has carried the stream's id.
    /// Until one does, no client can name the stream to resume it, so the
    /// events wait here rather than in the store. Most calls answer with
    /// plain JSON and never get further; see [`Publisher`].
    held: Option<Vec<Numbered>>,
    /// The stream got its last event.
    finished: bool,
}

/// One running call's stream, shared by its recorder and any resume.
type LiveStream = Arc<tokio::sync::Mutex<Live>>;

/// What a resume gets: the replayed events and, while the call runs, a
/// receiver for the rest.
type Resumed = (Vec<StoredEvent>, Option<mpsc::Receiver<Numbered>>);

/// Bounded set of recently deleted session IDs so post-DELETE tasks cannot
/// write stale events into the [`EventStore`] after `forget_session`.
#[derive(Default)]
struct DeletedSessions {
    set: HashSet<String>,
    ring: VecDeque<String>,
}

const MAX_DELETED_SESSIONS: usize = 4096;

impl DeletedSessions {
    fn mark(&mut self, session: &str) {
        if self.set.insert(session.to_owned()) {
            self.ring.push_back(session.to_owned());
            if self.ring.len() > MAX_DELETED_SESSIONS
                && let Some(old) = self.ring.pop_front()
            {
                self.set.remove(&old);
            }
        }
    }

    fn contains(&self, session: &str) -> bool {
        self.set.contains(session)
    }
}

/// The streams whose calls are still running, by `(session, stream)`, plus
/// the recently deleted sessions, so a call still winding down after `DELETE`
/// can't write its session's events back into the store.
///
/// Nothing here is kept per session beyond its running streams. A session's
/// end is the dispatcher's to signal, and it reaches every stream from there:
/// it cancels the session's calls, which ends their streams, and closes its
/// `GET` stream through `SessionStreams`, on `DELETE` and idle expiry alike.
#[derive(Clone)]
pub(super) struct ResumableStreams {
    live: Arc<Mutex<HashMap<(String, String), LiveStream>>>,
    deleted: Arc<Mutex<DeletedSessions>>,
    /// Serializes an [`EventStore`] write against the session deletion that
    /// must follow it. Sharded so forgetting one session doesn't block
    /// recording on every other one.
    store_gates: Arc<[tokio::sync::RwLock<()>; STORE_GATE_SHARDS]>,
}

impl Default for ResumableStreams {
    fn default() -> Self {
        Self {
            live: Arc::default(),
            deleted: Arc::default(),
            store_gates: Arc::new(std::array::from_fn(|_| tokio::sync::RwLock::new(()))),
        }
    }
}

const STORE_GATE_SHARDS: usize = 64;

/// One stream: what its task records and forwards through.
pub(super) struct Recorder(Handle);

/// The side of a held stream (see [`ResumableStreams::open_held`]) that
/// decides whether a client will ever see its id. Dropped without
/// publishing (its client hung up before the response began), it abandons
/// the stream: nobody can name it, so nothing it sends is kept.
pub(super) struct Publisher {
    handle: Handle,
    published: bool,
}

/// A stream's store, ids and live state, shared by its two sides.
struct Handle {
    streams: ResumableStreams,
    store: Arc<dyn EventStore>,
    session: String,
    stream: String,
    live: LiveStream,
    /// Set when a held stream's [`Publisher`] is dropped unpublished. Apart
    /// from `live`, whose lock a drop can't wait for.
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

impl ResumableStreams {
    /// `session` was deleted: tombstone it against `EventStore` writes from
    /// calls still winding down, stop following its streams, wait for writes
    /// that already passed the tombstone, then drop the session's events.
    ///
    /// The tombstone is set before taking a gate's write side, so a writer
    /// either observes it or finishes before this call forgets the session.
    pub(super) async fn terminate_session(&self, session: &str, store: Option<&dyn EventStore>) {
        self.deleted.lock().mark(session);
        self.live.lock().retain(|(s, _), _| s != session);
        {
            let _gate = self.store_gate(session).write().await;
            // A writer that had already passed the tombstone may have inserted
            // its stream while this call waited for it.
            self.live.lock().retain(|(s, _), _| s != session);
        }
        // The tombstone is set and every writer that passed it has finished:
        // no new writer can reach the store, so forgetting doesn't need to hold
        // up the other sessions that share this gate shard.
        if let Some(store) = store
            && let Err(e) = store.forget_session(session).await
        {
            tracing::warn!(error = %e, "could not drop a deleted session's events");
        }
    }

    fn store_gate(&self, session: &str) -> &tokio::sync::RwLock<()> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        session.hash(&mut hasher);
        &self.store_gates[hasher.finish() as usize % STORE_GATE_SHARDS]
    }

    /// How many sessions the endpoint keeps anything for here.
    #[cfg(test)]
    pub(super) fn sessions_held(&self) -> usize {
        let sessions: HashSet<String> = self.live.lock().keys().map(|(s, _)| s.clone()).collect();
        sessions.len()
    }

    pub(super) fn is_deleted(&self, session: &str) -> bool {
        self.deleted.lock().contains(session)
    }

    /// Open a stream that a response carries from the start (a session's
    /// `GET` stream), with `attached` receiving its events: every event is
    /// recorded as it is sent.
    pub(super) fn open(
        &self,
        store: Arc<dyn EventStore>,
        session: &str,
        attached: mpsc::Sender<Numbered>,
    ) -> Recorder {
        let stream = self.stream(store, session, attached, false);
        self.live.lock().insert(
            (stream.session.clone(), stream.stream.clone()),
            Arc::clone(&stream.live),
        );
        Recorder(stream)
    }

    /// Open a call's stream whose response may yet be plain JSON, with
    /// `attached` receiving its events. Nothing reaches the store unless the
    /// [`Publisher`] publishes it: a call answered with JSON leaves no
    /// trace there, and a store busy with calls no client can resume would
    /// fill, then evict on every new one.
    pub(super) fn open_held(
        &self,
        store: Arc<dyn EventStore>,
        session: &str,
        attached: mpsc::Sender<Numbered>,
    ) -> (Recorder, Publisher) {
        let stream = self.stream(store, session, attached, true);
        let publisher = Publisher {
            handle: Handle {
                streams: self.clone(),
                store: Arc::clone(&stream.store),
                session: stream.session.clone(),
                stream: stream.stream.clone(),
                live: Arc::clone(&stream.live),
                abandoned: Arc::clone(&stream.abandoned),
            },
            published: false,
        };
        (Recorder(stream), publisher)
    }

    fn stream(
        &self,
        store: Arc<dyn EventStore>,
        session: &str,
        attached: mpsc::Sender<Numbered>,
        held: bool,
    ) -> Handle {
        Handle {
            streams: self.clone(),
            store,
            session: session.to_owned(),
            stream: uuid::Uuid::new_v4().simple().to_string(),
            live: Arc::new(tokio::sync::Mutex::new(Live {
                next_seq: 1,
                attached: Some(attached),
                replaced: Arc::new(tokio::sync::Notify::new()),
                held: held.then(Vec::new),
                finished: false,
            })),
            abandoned: Arc::default(),
        }
    }

    /// Resume `stream` of `session` after event `after`: the events the store
    /// has since then, and (while the call still runs) a receiver for the
    /// rest. `None` when the store can't answer for that range.
    pub(super) async fn resume(
        &self,
        store: &dyn EventStore,
        session: &str,
        stream: &str,
        after: u64,
    ) -> Result<Option<Resumed>, EventStoreError> {
        let live = self
            .live
            .lock()
            .get(&(session.to_owned(), stream.to_owned()))
            .cloned();
        let Some(live) = live else {
            // Finished: the store has all of it.
            return Ok(store
                .replay(session, stream, after, u64::MAX)
                .await?
                .map(|events| (events, None)));
        };
        // Under the stream's lock, which the recorder holds while it records
        // and forwards: events before `next_seq` are in the store, and
        // everything from `next_seq` on comes to the new receiver.
        let mut live = live.lock().await;
        // Caught up already (the client saw the last event, or the stream has
        // none yet): nothing to ask the store, which may hold no record of a
        // stream that has recorded nothing.
        let events = if after.saturating_add(1) >= live.next_seq {
            Vec::new()
        } else {
            let Some(events) = store.replay(session, stream, after, live.next_seq).await? else {
                return Ok(None);
            };
            events
        };
        let (tx, rx) = mpsc::channel(super::sse::SSE_CHANNEL_CAPACITY);
        live.attached = Some(tx);
        live.replaced.notify_waiters();
        Ok(Some((events, Some(rx))))
    }
}

impl Publisher {
    /// The stream's id, as event ids carry it.
    pub(super) fn id(&self) -> &str {
        &self.handle.stream
    }

    /// A response is about to carry the stream's id, so a client may resume
    /// it: record what it holds, and from here on every event as it is sent.
    ///
    /// Under the stream's lock, as recording is, so a resume (which needs the
    /// id, so comes after this) finds every event before `next_seq` in the
    /// store.
    pub(super) async fn publish(mut self) {
        self.published = true;
        let Handle {
            streams,
            store,
            session,
            stream,
            live: shared,
            ..
        } = &self.handle;
        let mut live = shared.lock().await;
        let Some(held) = live.held.take() else {
            return;
        };
        let _gate = streams.store_gate(session).read().await;
        if streams.is_deleted(session) {
            return;
        }
        for (seq, message) in &held {
            if let Err(e) = store.append(session, stream, *seq, message).await {
                tracing::warn!(error = %e, "could not record an event; it can't be replayed");
            }
        }
        if live.finished {
            if let Err(e) = store.complete(session, stream).await {
                tracing::warn!(error = %e, "could not mark a stream complete");
            }
        } else {
            streams
                .live
                .lock()
                .insert((session.clone(), stream.clone()), Arc::clone(shared));
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        self.handle
            .abandoned
            .store(true, std::sync::atomic::Ordering::Release);
        // What it holds already goes now, if the recorder isn't mid-event;
        // if it is, its next event finds the stream abandoned.
        if let Ok(mut live) = self.handle.live.try_lock()
            && let Some(held) = &mut live.held
        {
            *held = Vec::new();
        }
    }
}

impl Recorder {
    /// The stream's id, as event ids carry it.
    pub(super) fn id(&self) -> &str {
        &self.0.stream
    }

    /// Whether a response is attached to carry the stream right now.
    pub(super) async fn attached(&self) -> bool {
        self.0
            .live
            .lock()
            .await
            .attached
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// Number `message`, record it (or hold it, until the stream is
    /// published), and hand it to the attached response, if one is still
    /// there.
    ///
    /// Numbering and recording happen under the stream's lock, which is what
    /// lets a resume trust that everything before `next_seq` is in the store.
    /// The hand-off doesn't: a response whose reader has stalled used to hold
    /// the lock for as long as it stalled, and so block the very resume that
    /// would replace it.
    pub(super) async fn emit(&self, message: JsonRpcMessage) {
        let Handle {
            store,
            session,
            stream,
            ..
        } = &self.0;
        let (seq, tx, replaced) = {
            let mut live = self.0.live.lock().await;
            let seq = live.next_seq;
            live.next_seq += 1;
            if let Some(held) = &mut live.held {
                if self.0.abandoned.load(std::sync::atomic::Ordering::Acquire) {
                    // Still held, so never recorded, but kept for nobody.
                    *held = Vec::new();
                    return;
                }
                held.push((seq, message.clone()));
            } else if !self
                .0
                .streams
                .append_event(store.as_ref(), session, stream, seq, &message)
                .await
            {
                return;
            }
            let Some(tx) = live.attached.clone() else {
                return;
            };
            (seq, tx, Arc::clone(&live.replaced))
        };
        // Armed before the lock is released, so a resume that replaces the
        // response between here and the send still wakes it.
        let replaced = replaced.notified();
        tokio::pin!(replaced);
        replaced.as_mut().enable();
        let delivered = tokio::select! {
            sent = tx.send((seq, message)) => sent.is_ok(),
            // Replaced: the resume read this event from the store.
            () = replaced => return,
        };
        if !delivered {
            let mut live = self.0.live.lock().await;
            // Only if it is still the response that went away: a resume may
            // have attached a new one meanwhile.
            if live
                .attached
                .as_ref()
                .is_some_and(|now| now.same_channel(&tx))
            {
                live.attached = None;
            }
        }
    }

    /// The call is over: mark the stream complete and stop tracking it. A
    /// stream still held was never published, so the store never saw it;
    /// if it is published later, [`Publisher::publish`] completes it.
    pub(super) async fn finish(self) {
        let Handle {
            streams,
            store,
            session,
            stream,
            live,
            ..
        } = self.0;
        {
            let mut live = live.lock().await;
            live.finished = true;
            if live.held.is_some() {
                return;
            }
        }
        streams
            .complete_stream(store.as_ref(), &session, &stream)
            .await;
        streams.live.lock().remove(&(session, stream));
    }
}

impl ResumableStreams {
    /// Record one event unless the session has been deleted. The caller holds
    /// the stream's lock, so events of one stream stay ordered.
    async fn append_event(
        &self,
        store: &dyn EventStore,
        session: &str,
        stream: &str,
        seq: u64,
        message: &JsonRpcMessage,
    ) -> bool {
        let _gate = self.store_gate(session).read().await;
        if self.is_deleted(session) {
            return false;
        }
        if let Err(e) = store.append(session, stream, seq, message).await {
            tracing::warn!(error = %e, "could not record an event; it can't be replayed");
        }
        true
    }

    /// Mark a stream complete unless its session has been deleted.
    async fn complete_stream(&self, store: &dyn EventStore, session: &str, stream: &str) {
        let _gate = self.store_gate(session).read().await;
        if self.is_deleted(session) {
            return;
        }
        if let Err(e) = store.complete(session, stream).await {
            tracing::warn!(error = %e, "could not mark a stream complete");
        }
    }
}

/// `{stream}:{seq}`.
fn event_id(stream: &str, seq: u64) -> String {
    format!("{stream}:{seq}")
}

/// Maximum accepted `Last-Event-ID` length in bytes.
const MAX_EVENT_ID_LEN: usize = 256;

/// Split a `Last-Event-ID` back into `(stream, seq)`. Rejects empty,
/// oversized, or non-visible-ASCII IDs.
pub(super) fn parse_event_id(id: &str) -> Option<(&str, u64)> {
    if id.is_empty()
        || id.len() > MAX_EVENT_ID_LEN
        || !id.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return None;
    }
    let (stream, seq) = id.rsplit_once(':')?;
    if stream.is_empty() {
        return None;
    }
    Some((stream, seq.parse().ok()?))
}

fn numbered_event(codec: &DefaultCodec, stream: &str, seq: u64, msg: &JsonRpcMessage) -> Event {
    sse_event(codec, msg).id(event_id(stream, seq))
}

/// A resumable response stream: (if `prime`) the priming event, the replayed
/// `events`, then whatever `live` delivers, ending with the call's response.
/// With `polling`, the connection closes after `close_after` with a `retry`
/// field instead, and the client polls the stream back; `hold` (a stream
/// slot, say) lives as long as the connection.
///
/// "The server SHOULD immediately send an SSE event consisting of an event ID
/// and an empty `data` field in order to prime the client to reconnect."
pub(super) fn resumable_stream(
    codec: DefaultCodec,
    stream: String,
    prime: bool,
    events: Vec<Numbered>,
    live: Option<mpsc::Receiver<Numbered>>,
    (keepalive, polling): (Duration, Option<super::SsePolling>),
    (hold, session_close): (
        Option<Box<dyn Send + Sync>>,
        Option<turbomcp_service::CancellationToken>,
    ),
) -> Response {
    // Callers pass `polling = None` for `2025-06-18` (which has no polling);
    // resumed `2025-11-25` GET streams pass `prime = false` with `polling = Some(...)`
    // so SEP-1699 polling continues across reconnects.
    let ended = events
        .iter()
        .any(|(_, m)| matches!(m, JsonRpcMessage::Response(_)));
    let mut head: Vec<Result<Event, Infallible>> = Vec::new();
    head.extend(
        events
            .iter()
            .map(|(seq, msg)| Ok(numbered_event(&codec, &stream, *seq, msg))),
    );
    let tail_stream = stream.clone();
    // "If the server does close the connection prior to terminating the SSE
    // stream, it SHOULD send an SSE event with a standard `retry` field
    // before closing the connection."
    let deadline = polling.map(|p| tokio::time::Instant::now() + p.close_after);
    // Set when the stream is cut short for polling, so the close event, with
    // its `retry`, goes out after the last event.
    let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cut_short = Arc::clone(&polled);
    let tail = futures::stream::unfold(
        live.filter(|_| !ended).map(|rx| (rx, hold, session_close)),
        move |live| {
            let stream = tail_stream.clone();
            let cut_short = Arc::clone(&cut_short);
            async move {
                let (mut rx, hold, session_close) = live?;
                if session_close
                    .as_ref()
                    .is_some_and(turbomcp_service::CancellationToken::is_cancelled)
                {
                    return None;
                }
                let next = match (deadline, session_close.as_ref()) {
                    (Some(at), Some(close)) => tokio::select! {
                        biased;
                        () = close.cancelled() => return None,
                        next = rx.recv() => next,
                        () = tokio::time::sleep_until(at) => {
                            cut_short.store(true, std::sync::atomic::Ordering::SeqCst);
                            return None;
                        }
                    },
                    (Some(at), None) => tokio::select! {
                        next = rx.recv() => next,
                        () = tokio::time::sleep_until(at) => {
                            cut_short.store(true, std::sync::atomic::Ordering::SeqCst);
                            return None;
                        }
                    },
                    (None, Some(close)) => tokio::select! {
                        biased;
                        () = close.cancelled() => return None,
                        next = rx.recv() => next,
                    },
                    (None, None) => rx.recv().await,
                };
                let (seq, msg) = next?;
                let event = numbered_event(&codec, &stream, seq, &msg);
                let next = (!matches!(msg, JsonRpcMessage::Response(_))).then_some((
                    rx,
                    hold,
                    session_close,
                ));
                Some((Ok::<_, Infallible>(event), next))
            }
        },
    );
    let body = futures::StreamExt::chain(futures::stream::iter(head), tail);
    let sse = Sse::new(body).keep_alive(KeepAlive::new().interval(keepalive).text("keep-alive"));
    let response = (
        [(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        )],
        sse,
    )
        .into_response();
    let retry = polling.map(|p| p.retry);
    if !prime && retry.is_none() {
        return response;
    }
    // The priming event is "an event ID and an empty data field", and the
    // polling close event a `retry` and an empty data field, both written
    // out by hand: axum drops an empty `data`, and an event with no data
    // field at all is one SSE parsers never surface, its id and `retry`
    // included, so the client would have nothing to resume from, or come
    // back on its own schedule.
    let (parts, body) = response.into_parts();
    let primer = prime.then(|| Bytes::from(format!("id: {}\ndata: \n\n", event_id(&stream, 0))));
    let close = futures::stream::once(async move {
        retry
            .filter(|_| polled.load(std::sync::atomic::Ordering::SeqCst))
            .map(|retry| Bytes::from(format!(": poll\nretry: {}\ndata: \n\n", retry.as_millis())))
    });
    let body = futures::StreamExt::chain(
        futures::stream::iter(primer.map(Ok::<_, axum::Error>)),
        futures::StreamExt::chain(
            body.into_data_stream(),
            futures::StreamExt::filter_map(close, |chunk| futures::future::ready(chunk.map(Ok))),
        ),
    );
    Response::from_parts(parts, axum::body::Body::from_stream(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;
    use turbomcp_core::JsonRpcNotification;

    fn note(n: u64) -> JsonRpcMessage {
        JsonRpcNotification::new(format!("n{n}"), None).into()
    }

    /// A notification whose serialized form is about `bytes` long.
    fn sized(bytes: usize) -> JsonRpcMessage {
        JsonRpcNotification::new("n", Some(serde_json::json!({ "pad": "x".repeat(bytes) }))).into()
    }

    struct GatedStore {
        inner: InMemoryEventStore,
        calls: std::sync::Mutex<Vec<&'static str>>,
        append_started: Notify,
        release_append: Notify,
    }

    impl GatedStore {
        fn new() -> Self {
            Self {
                inner: InMemoryEventStore::new(),
                calls: std::sync::Mutex::new(Vec::new()),
                append_started: Notify::new(),
                release_append: Notify::new(),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl EventStore for GatedStore {
        fn append<'a>(
            &'a self,
            session: &'a str,
            stream: &'a str,
            seq: u64,
            message: &'a JsonRpcMessage,
        ) -> EventFuture<'a, Result<(), EventStoreError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("append:start");
                self.append_started.notify_one();
                self.release_append.notified().await;
                let result = self.inner.append(session, stream, seq, message).await;
                self.calls.lock().unwrap().push("append:end");
                result
            })
        }

        fn replay<'a>(
            &'a self,
            session: &'a str,
            stream: &'a str,
            after: u64,
            before: u64,
        ) -> EventFuture<'a, Result<Option<Vec<StoredEvent>>, EventStoreError>> {
            self.inner.replay(session, stream, after, before)
        }

        fn complete<'a>(
            &'a self,
            session: &'a str,
            stream: &'a str,
        ) -> EventFuture<'a, Result<(), EventStoreError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("complete");
                self.inner.complete(session, stream).await
            })
        }

        fn forget_session<'a>(
            &'a self,
            session: &'a str,
        ) -> EventFuture<'a, Result<(), EventStoreError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("forget");
                self.inner.forget_session(session).await
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deletion_waits_for_an_append_that_already_passed_the_tombstone() {
        let store = Arc::new(GatedStore::new());
        let streams = ResumableStreams::default();
        let (tx, _rx) = mpsc::channel(8);
        let recorder = streams.open(store.clone(), "s", tx);
        let emit = tokio::spawn(async move { recorder.emit(note(1)).await });

        store.append_started.notified().await;
        let deleting = {
            let streams = streams.clone();
            let store = store.clone();
            tokio::spawn(async move { streams.terminate_session("s", Some(store.as_ref())).await })
        };
        let mut deleting = deleting;
        while !streams.is_deleted("s") {
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut deleting)
                .await
                .is_err(),
            "deletion passed an append that was already in flight"
        );
        assert_eq!(store.calls(), ["append:start"]);

        store.release_append.notify_one();
        tokio::time::timeout(Duration::from_secs(1), emit)
            .await
            .expect("append did not finish")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), deleting)
            .await
            .expect("deletion did not finish")
            .unwrap();
        assert_eq!(store.calls(), ["append:start", "append:end", "forget"]);
    }

    #[tokio::test]
    async fn a_stream_finishing_after_its_session_was_deleted_does_not_write() {
        let store = Arc::new(GatedStore::new());
        let streams = ResumableStreams::default();
        let (tx, _rx) = mpsc::channel(8);
        let recorder = streams.open(store.clone(), "s", tx);

        streams.terminate_session("s", Some(store.as_ref())).await;
        recorder.finish().await;

        assert_eq!(store.calls(), ["forget"]);
    }

    /// The store stays within its byte budget: finished streams go first,
    /// then the oldest events of the largest live one.
    #[tokio::test]
    async fn the_store_keeps_to_its_byte_budget() {
        let store = InMemoryEventStore::new().with_max_bytes(10_000);
        for seq in 1..=4 {
            store.append("s", "done", seq, &sized(2_000)).await.unwrap();
        }
        store.complete("s", "done").await.unwrap();
        for seq in 1..=4 {
            store.append("s", "live", seq, &sized(2_000)).await.unwrap();
        }
        assert!(store.lock().bytes <= 10_000);
        assert!(
            store
                .replay("s", "done", 0, u64::MAX)
                .await
                .unwrap()
                .is_none(),
            "the finished stream went first"
        );
        assert_eq!(
            store
                .replay("s", "live", 0, u64::MAX)
                .await
                .unwrap()
                .unwrap()
                .len(),
            4
        );
        // Now only the live stream can give way, oldest event first.
        for seq in 5..=6 {
            store.append("s", "live", seq, &sized(2_000)).await.unwrap();
        }
        assert!(store.lock().bytes <= 10_000);
        assert!(
            store
                .replay("s", "live", 0, u64::MAX)
                .await
                .unwrap()
                .is_none(),
            "a resume from before the shed events is refused"
        );
        let kept = store
            .replay("s", "live", 2, u64::MAX)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.last().unwrap().seq, 6);

        // One message larger than the whole budget isn't kept at all.
        store.append("s", "huge", 1, &sized(20_000)).await.unwrap();
        assert!(
            store
                .replay("s", "huge", 0, u64::MAX)
                .await
                .unwrap()
                .is_none()
        );
        store.forget_session("s").await.unwrap();
        assert_eq!(store.lock().bytes, 0, "the byte count follows removals");
    }

    #[tokio::test]
    async fn the_store_replays_a_range_and_refuses_a_gap() {
        let store = InMemoryEventStore::new().with_events_per_stream(3);
        for seq in 1..=5 {
            store.append("s", "a", seq, &note(seq)).await.unwrap();
        }
        let seqs = |events: Vec<StoredEvent>| events.iter().map(|e| e.seq).collect::<Vec<_>>();
        assert_eq!(
            seqs(store.replay("s", "a", 3, 5).await.unwrap().unwrap()),
            [4]
        );
        assert_eq!(
            seqs(store.replay("s", "a", 2, u64::MAX).await.unwrap().unwrap()),
            [3, 4, 5]
        );
        assert!(
            store.replay("s", "a", 1, u64::MAX).await.unwrap().is_none(),
            "event 2 was dropped, so a resume from 1 would have a gap"
        );
        assert!(store.replay("other", "a", 0, 9).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_finished_stream_expires_and_sessions_are_forgotten() {
        let store = InMemoryEventStore::new()
            .with_retention(Duration::ZERO)
            .with_max_streams(10);
        store.append("s", "a", 1, &note(1)).await.unwrap();
        store.complete("s", "a").await.unwrap();
        store.append("s", "b", 1, &note(1)).await.unwrap();
        assert!(
            store.replay("s", "a", 0, 9).await.unwrap().is_none(),
            "retention passed"
        );
        store.forget_session("s").await.unwrap();
        assert!(store.replay("s", "b", 0, 9).await.unwrap().is_none());
    }

    /// A full store gives up the stream that finished first, then the next,
    /// and only when none has finished, a running one.
    #[tokio::test]
    async fn a_full_store_evicts_in_the_order_streams_finished() {
        let store = InMemoryEventStore::new().with_max_streams(3);
        for stream in ["a", "b", "c"] {
            store.append("s", stream, 1, &note(1)).await.unwrap();
        }
        store.complete("s", "b").await.unwrap();
        store.complete("s", "a").await.unwrap();
        let kept =
            |store: &InMemoryEventStore, stream: &str| store.lock().get("s", stream).is_some();

        store.append("t", "d", 1, &note(1)).await.unwrap();
        assert!(!kept(&store, "b"), "b finished first, so it went first");
        assert!(kept(&store, "a"));
        store.append("t", "e", 1, &note(1)).await.unwrap();
        assert!(!kept(&store, "a"));
        // c, d and e are all running: one of them gives way to f.
        store.append("t", "f", 1, &note(1)).await.unwrap();
        assert_eq!(store.lock().streams, 3);
        assert!(store.lock().finished.is_empty());

        store.complete("t", "f").await.unwrap();
        store.forget_session("t").await.unwrap();
        store.forget_session("s").await.unwrap();
        let logs = store.lock();
        assert_eq!((logs.streams, logs.bytes), (0, 0));
        assert!(
            logs.finished.is_empty() && logs.created.is_empty(),
            "a forgotten stream leaves the orders too"
        );
        assert!(logs.sessions.is_empty());
    }

    /// The creation order holds exactly the streams the store holds, however
    /// each one left: a retention expiry, an eviction to make room, the
    /// per-session cap, or its session being forgotten.
    #[tokio::test]
    async fn the_creation_order_holds_only_live_streams() {
        let store = InMemoryEventStore::new()
            .with_max_streams(4)
            .with_max_streams_per_session(2)
            .with_retention(Duration::ZERO);
        let in_step = |store: &InMemoryEventStore| {
            let logs = store.lock();
            assert_eq!(logs.created.len(), logs.streams, "order and streams agree");
        };
        for round in 0..100 {
            let session = format!("s{round}");
            // Two streams, then a third past the per-session cap.
            for stream in ["a", "b", "c"] {
                store.append(&session, stream, 1, &note(1)).await.unwrap();
                in_step(&store);
            }
            // One finishes and expires at once; the next new stream sweeps it.
            store.complete(&session, "c").await.unwrap();
            store.append(&session, "d", 1, &note(1)).await.unwrap();
            in_step(&store);
            if round % 2 == 0 {
                store.forget_session(&session).await.unwrap();
                in_step(&store);
            }
        }
        let logs = store.lock();
        assert!(logs.streams <= 4);
        assert!(logs.created.len() <= 4, "{} entries", logs.created.len());
    }

    /// A session at its stream cap gives up a finished stream first, the
    /// one that finished first, and only then its oldest running one. The
    /// victim used to be whichever running stream the map yielded first.
    #[tokio::test]
    async fn a_session_at_its_cap_gives_up_its_oldest_stream() {
        let store = InMemoryEventStore::new().with_max_streams_per_session(8);
        let kept = |store: &InMemoryEventStore, session: &str, stream: &str| {
            store.lock().get(session, stream).is_some()
        };
        for round in 0..20 {
            let session = format!("s{round}");
            for n in 0..8 {
                store
                    .append(&session, &format!("r{n}"), 1, &note(1))
                    .await
                    .unwrap();
            }
            store.append(&session, "new", 1, &note(1)).await.unwrap();
            assert!(
                !kept(&store, &session, "r0"),
                "the oldest running stream went"
            );
            assert!(kept(&store, &session, "r1"));

            store.complete(&session, "r5").await.unwrap();
            store.complete(&session, "r3").await.unwrap();
            store.append(&session, "newer", 1, &note(1)).await.unwrap();
            assert!(!kept(&store, &session, "r5"), "the first to finish went");
            assert!(kept(&store, &session, "r3") && kept(&store, &session, "r1"));
        }
    }

    /// A held stream whose response went away unpublished (its client hung
    /// up before the upgrade) keeps nothing: no client can ever name it. Its
    /// call ran on, and every message it sent was held until the call ended,
    /// an hour of progress for an hour-long call.
    #[tokio::test]
    async fn an_abandoned_held_stream_keeps_nothing() {
        let store = Arc::new(InMemoryEventStore::new());
        let streams = ResumableStreams::default();
        let (tx, rx) = mpsc::channel(8);
        let (recorder, publisher) = streams.open_held(store.clone(), "s", tx);
        recorder.emit(note(1)).await;
        drop((publisher, rx));
        for n in 2..=100 {
            recorder.emit(note(n)).await;
        }
        let held = recorder
            .0
            .live
            .lock()
            .await
            .held
            .as_ref()
            .map_or(0, Vec::len);
        assert_eq!(held, 0, "{held} messages held for nobody");
        recorder.finish().await;
        assert_eq!(store.lock().streams, 0, "nor does the store");
    }

    /// A running stream evicted to make room, then recorded to again, starts
    /// over in the store. A resume from before the eviction would skip what
    /// went with it, so it is refused, as any other gap is.
    #[tokio::test]
    async fn a_stream_recreated_after_eviction_refuses_a_resume_across_the_gap() {
        let store = InMemoryEventStore::new().with_max_streams(2);
        for seq in 1..=10 {
            store.append("s", "a", seq, &note(seq)).await.unwrap();
        }
        store.append("t", "x", 1, &note(1)).await.unwrap();
        store.append("t", "y", 1, &note(1)).await.unwrap();
        assert!(store.lock().get("s", "a").is_none(), "evicted");

        store.append("s", "a", 11, &note(11)).await.unwrap();
        assert!(
            store.replay("s", "a", 5, u64::MAX).await.unwrap().is_none(),
            "events 6 to 10 are gone"
        );
        let seqs = |events: Vec<StoredEvent>| events.iter().map(|e| e.seq).collect::<Vec<_>>();
        assert_eq!(
            seqs(store.replay("s", "a", 10, u64::MAX).await.unwrap().unwrap()),
            [11],
            "a client that saw 10 misses nothing"
        );
    }

    /// A held stream reaches the store only once published, whether that
    /// happens while its call runs or after it finished.
    #[tokio::test]
    async fn a_held_stream_reaches_the_store_only_when_published() {
        let store = Arc::new(InMemoryEventStore::new());
        let streams = ResumableStreams::default();
        let seqs = |events: Vec<StoredEvent>| events.iter().map(|e| e.seq).collect::<Vec<_>>();
        let tracked = |id: &str| streams.live.lock().contains_key(&("s".into(), id.into()));

        // Answered with JSON: never published, so never recorded.
        let (tx, _rx) = mpsc::channel(8);
        let (recorder, publisher) = streams.open_held(store.clone(), "s", tx);
        recorder.emit(note(1)).await;
        recorder.finish().await;
        drop(publisher);
        assert_eq!(store.lock().streams, 0);
        assert!(streams.live.lock().is_empty());

        // Published after its call finished: all of it, already complete.
        let (tx, _rx) = mpsc::channel(8);
        let (recorder, publisher) = streams.open_held(store.clone(), "s", tx);
        let id = publisher.id().to_owned();
        recorder.emit(note(1)).await;
        recorder.emit(note(2)).await;
        recorder.finish().await;
        publisher.publish().await;
        let replayed = store.replay("s", &id, 0, u64::MAX).await.unwrap();
        assert_eq!(seqs(replayed.unwrap()), [1, 2]);
        assert!(store.lock().get("s", &id).unwrap().finished.is_some());
        assert!(!tracked(&id), "a finished call has nothing live to follow");

        // Published while it runs: what it held, then each event as it goes.
        let (tx, _rx) = mpsc::channel(8);
        let (recorder, publisher) = streams.open_held(store.clone(), "s", tx);
        let id = publisher.id().to_owned();
        recorder.emit(note(1)).await;
        publisher.publish().await;
        assert!(tracked(&id), "a resume can follow it live");
        recorder.emit(note(2)).await;
        let replayed = store.replay("s", &id, 0, u64::MAX).await.unwrap();
        assert_eq!(seqs(replayed.unwrap()), [1, 2]);
        recorder.finish().await;
        assert!(!tracked(&id));
        assert!(store.lock().get("s", &id).unwrap().finished.is_some());
    }

    #[test]
    fn event_ids_round_trip() {
        assert_eq!(parse_event_id(&event_id("abc", 7)), Some(("abc", 7)));
        assert_eq!(parse_event_id("garbage"), None);
        assert_eq!(parse_event_id("abc:x"), None);
    }
}
