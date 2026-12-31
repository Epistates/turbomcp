//! Subscription registry + [`ServerNotifier`] — both protocol versions.
//!
//! **Draft (`subscriptions/listen`):** a subscription is `(connection,
//! listen-request id)` plus the filter subset the server agreed to honor
//! (subscriptions spec: the server **MUST NOT** send notification types the
//! client didn't opt in to), delivered through the connection's [`Peer`]. A
//! closed peer means the connection went, and the subscription is pruned on
//! the spot (on stdio the server holds no subscription state across
//! reconnections, per spec). Pruning also runs when a *new* subscription is
//! recorded, because a server whose data never changes never publishes and
//! would otherwise keep every subscription any departed client ever opened.
//!
//! **Legacy (`2025-11-25`):** subscriptions are per *session* —
//! `resources/subscribe` adds a URI; `*_list_changed` goes to every live
//! legacy session unconditionally (the old protocol has no opt-in filter; the
//! capability advertisement is the contract). Delivery prefers the session's
//! HTTP `GET` SSE stream (from the transport's [`SessionStreams`]) and falls
//! back to the byte-pipe connection the session was last seen on (stdio).
//! Routes without a reachable stream are kept (an HTTP client may open its
//! `GET` stream later). A route exists only for a live session and goes when
//! the session ends, so the session store's capacity bounds the table.
//!
//! `*_list_changed` publishes are coalesced: bursts inside
//! [`COALESCE_WINDOW_MS`] collapse into one notification per kind.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use parking_lot::{Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use turbomcp_core::{
    CancellationToken, Extensions, JsonRpcMessage, JsonRpcNotification, McpError, RequestContext,
    RequestId, SessionId, meta,
};
use turbomcp_protocol::methods;
use turbomcp_protocol::v2026_07_28::types as v0728;
use turbomcp_service::spi::SessionStreams;
use turbomcp_service::{Delivery, Peer, Reserved};

/// How long a `*_list_changed` burst is allowed to accumulate before the one
/// coalesced notification goes out.
pub(crate) const COALESCE_WINDOW_MS: u64 = 50;

/// The list-changed notification kinds (also the coalescing slots).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ListChangedKind {
    Tools,
    Resources,
    Prompts,
}

impl ListChangedKind {
    fn method(self) -> &'static str {
        match self {
            Self::Tools => methods::notification::TOOLS_LIST_CHANGED,
            Self::Resources => methods::notification::RESOURCES_LIST_CHANGED,
            Self::Prompts => methods::notification::PROMPTS_LIST_CHANGED,
        }
    }

    fn slot(self) -> usize {
        match self {
            Self::Tools => 0,
            Self::Resources => 1,
            Self::Prompts => 2,
        }
    }

    fn change(self) -> crate::bus::Change {
        match self {
            Self::Tools => crate::bus::Change::ToolsListChanged,
            Self::Resources => crate::bus::Change::ResourcesListChanged,
            Self::Prompts => crate::bus::Change::PromptsListChanged,
        }
    }

    fn wants(self, filter: &v0728::SubscriptionFilter) -> bool {
        match self {
            Self::Tools => filter.tools_list_changed == Some(true),
            Self::Resources => filter.resources_list_changed == Some(true),
            Self::Prompts => filter.prompts_list_changed == Some(true),
        }
    }
}

/// Upper bound on the resource URIs one session (legacy `resources/subscribe`)
/// or one `subscriptions/listen` filter may watch. Every publish scans them,
/// so an unbounded set was memory and CPU a single peer could grow at will.
pub(crate) const MAX_URIS_PER_SESSION: usize = 1024;

/// Upper bound on concurrent draft (`subscriptions/listen`) subscriptions on a
/// single connection. There is deliberately no server-wide count: one client
/// filling it would refuse every other's subscriptions. The transports bound
/// the connections a client may open instead (on Streamable HTTP each listen
/// holds a stream from the per-client stream budget), so the total is bounded
/// by their limits times this one.
pub(crate) const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 64;

/// A legacy session's delivery route: where its messages go and which
/// resource URIs it subscribed to.
struct LegacyRoute {
    /// The connection the session was last seen on: the stdio delivery path
    /// (on HTTP, a finished request's stream, closed and so never used).
    connection: Option<Peer>,
    /// The HTTP transport's registry of session `GET` streams, when the
    /// session rides Streamable HTTP.
    streams: Option<SessionStreams>,
    /// The URIs it subscribed to, each with who subscribed (the session's
    /// caller at the time).
    uris: HashMap<String, Subscriber>,
    /// Milliseconds since the registry's `epoch` when the session last sent
    /// anything (updated with a 1s debounce on the read-lock fast path).
    last_seen_ms: AtomicU64,
}

impl LegacyRoute {
    fn new(now_ms: u64) -> Self {
        Self {
            connection: None,
            streams: None,
            uris: HashMap::new(),
            last_seen_ms: AtomicU64::new(now_ms),
        }
    }

    /// Where a session-scoped publish (list_changed, resources/updated) goes:
    /// the HTTP `GET` stream first, then the byte-pipe connection. `None` is
    /// not an error; an HTTP client may simply not have its stream open.
    fn peer(&self, session: &str) -> Option<Peer> {
        self.streams
            .as_ref()
            .and_then(|streams| streams.get(session))
            .or_else(|| self.connection.clone().filter(Peer::is_open))
    }
}

/// A draft subscription: where it is delivered and what it asked for.
struct Subscription {
    peer: Peer,
    /// Who opened it.
    subscriber: Subscriber,
    filter: v0728::SubscriptionFilter,
    /// The filter's resource URIs, as a set: every `resources/updated`
    /// checks each subscription, which scanned up to 1,024 URIs apiece.
    uris: HashSet<String>,
}

impl Subscription {
    /// The URIs it watches, each with who watches it. (`uris` is the
    /// filter's list as a set, so a URI listed twice counts once.)
    fn watches(&self) -> Vec<(String, Subscriber)> {
        self.uris
            .iter()
            .map(|uri| (uri.clone(), self.subscriber.clone()))
            .collect()
    }
}

/// Shared map of live subscriptions; dispatcher clones share it via `Arc`.
pub(crate) struct SubscriptionRegistry {
    inner: Mutex<HashMap<(String, RequestId), Subscription>>,
    /// Inverted index: URI → draft `(connection_id, request_id)` subscribers.
    draft_by_uri: Mutex<HashMap<String, HashSet<(String, RequestId)>>>,
    /// Legacy (`2025-11-25`) per-session routes, keyed by session id.
    /// Read-mostly: steady-state calls check route identity under a shared read
    /// lock and only acquire a write lock on route creation or handle changes.
    legacy: RwLock<HashMap<String, LegacyRoute>>,
    /// Monotonic origin for debounced `last_seen_ms` timestamps.
    epoch: Instant,
    /// Inverted index: URI → legacy `session_id` subscribers.
    legacy_by_uri: Mutex<HashMap<String, HashSet<String>>>,
    /// One pending-flush flag per [`ListChangedKind`] slot (local delivery).
    pending: [AtomicBool; 3],
    /// One pending-flush flag per [`ListChangedKind`] slot (bus publish).
    bus_pending: [AtomicBool; 3],
    /// The most legacy routes kept: the session backend's capacity (`0` for
    /// [`SessionStore::DEFAULT_CAPACITY`]).
    ///
    /// [`SessionStore::DEFAULT_CAPACITY`]: crate::SessionStore::DEFAULT_CAPACITY
    route_capacity: AtomicUsize,
    /// How many subscriptions (sessions and listen filters) of each
    /// subscriber watch each URI.
    watched: Mutex<HashMap<(String, Subscriber), usize>>,
    /// Told when a subscriber starts watching a URI or stops.
    watcher: std::sync::OnceLock<Watcher>,
    /// The connections whose close is awaited, each once: see
    /// [`end_with`](Self::end_with).
    awaiting_close: Mutex<HashSet<String>>,
}

impl Default for SubscriptionRegistry {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            draft_by_uri: Mutex::default(),
            legacy: RwLock::default(),
            epoch: Instant::now(),
            legacy_by_uri: Mutex::default(),
            pending: Default::default(),
            bus_pending: Default::default(),
            route_capacity: AtomicUsize::new(0),
            watched: Mutex::default(),
            watcher: std::sync::OnceLock::new(),
            awaiting_close: Mutex::default(),
        }
    }
}

/// Who watches a resource: the caller behind a `resources/subscribe`, or a
/// `subscriptions/listen` whose filter names it.
/// [`WithResources::watch_resource`](crate::WithResources::watch_resource)
/// hears when each starts and stops, and
/// [`ServerNotifier::resource_updated_to`] picks among them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Subscriber {
    /// The caller's principal
    /// ([`Identity::principal_key`](turbomcp_core::Identity::principal_key));
    /// `None` for an anonymous caller.
    pub principal: Option<String>,
    /// The `2025-*` session it subscribed on; `None` on `2026-07-28`,
    /// which has no sessions.
    pub session: Option<SessionId>,
}

impl Subscriber {
    /// The caller `principal`, on `session`.
    #[must_use]
    pub fn new(principal: Option<String>, session: Option<SessionId>) -> Self {
        Self { principal, session }
    }

    /// The caller of the request `ctx` describes.
    #[must_use]
    pub fn of(ctx: &RequestContext) -> Self {
        Self::new(
            ctx.identity.principal_key(),
            ctx.extensions.get::<SessionId>().cloned(),
        )
    }
}

/// Bounded capacity of the watcher hook event channel.
const WATCHER_QUEUE_CAPACITY: usize = 4096;

/// Runs the server's watch hooks, in the order the registry saw the events,
/// on one task of its own (started with the first event, which always comes
/// from inside the runtime).
pub(crate) struct Watcher {
    tx: tokio::sync::mpsc::Sender<WatchEvent>,
    rx: Mutex<Option<tokio::sync::mpsc::Receiver<WatchEvent>>>,
    run: Arc<WatchHook>,
}

/// A subscriber started watching a URI (with the request that subscribed),
/// or stopped.
pub(crate) enum WatchEvent {
    Start(Box<crate::WatchContext>, String),
    Stop(Subscriber, String),
}

/// Runs the server's hook for one [`WatchEvent`].
pub(crate) type WatchHook =
    dyn Fn(WatchEvent) -> Option<futures::future::BoxFuture<'static, ()>> + Send + Sync;

impl Watcher {
    pub(crate) fn new(run: Arc<WatchHook>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(WATCHER_QUEUE_CAPACITY);
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
            run,
        }
    }

    fn send(&self, event: WatchEvent) {
        if let Some(mut rx) = self.rx.lock().take() {
            let run = Arc::clone(&self.run);
            tokio::spawn(async move {
                while let Some(event) = rx.recv().await {
                    let fut =
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(event)))
                        {
                            Ok(fut) => fut,
                            Err(_) => {
                                tracing::error!(
                                    "resource watcher hook panicked while constructing future"
                                );
                                continue;
                            }
                        };
                    if let Some(hook) = fut
                        && let Err(panic) = turbomcp_service::spi::catch_panic(hook).await
                    {
                        tracing::error!(panic, "resource watcher hook panicked");
                    }
                }
            });
        }
        if let Err(err) = self.tx.try_send(event) {
            tracing::warn!(error = %err, "resource watcher queue full; dropping watch transition");
        }
    }
}

impl SubscriptionRegistry {
    /// Tell `watcher` when a URI gains its first watcher or loses its last.
    pub(crate) fn set_watcher(&self, watcher: Watcher) {
        let _ = self.watcher.set(watcher);
    }

    /// Count each of `more` (URIs `origin`'s subscriber watches, on the
    /// strength of the request it describes) watched once more and each of
    /// `less` (a URI and who watches it) once less, telling the watcher when
    /// a subscriber starts watching a URI and when it stops.
    fn watch(
        &self,
        more: Option<(&crate::WatchContext, Vec<String>)>,
        less: impl IntoIterator<Item = (String, Subscriber)>,
    ) {
        let mut events = Vec::new();
        {
            let mut watched = self.watched.lock();
            if let Some((origin, uris)) = more {
                for uri in uris {
                    let count = watched
                        .entry((uri.clone(), origin.subscriber.clone()))
                        .or_default();
                    *count += 1;
                    if *count == 1 {
                        events.push(WatchEvent::Start(Box::new(origin.clone()), uri));
                    }
                }
            }
            for key in less {
                if let Some(count) = watched.get_mut(&key) {
                    *count -= 1;
                    if *count == 0 {
                        watched.remove(&key);
                        let (uri, subscriber) = key;
                        events.push(WatchEvent::Stop(subscriber, uri));
                    }
                }
            }
        }
        if let Some(watcher) = self.watcher.get() {
            for event in events {
                watcher.send(event);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, peer: &Peer, id: &RequestId, filter: v0728::SubscriptionFilter) {
        let _ = self.insert_with(peer, id, filter, tests::anyone(), || {});
    }

    /// [`insert`](Self::insert), queueing `ack` in the same step.
    ///
    /// The acknowledgement has to be the first message on the stream, and
    /// nothing published after the client holds it may be missed. Sending it
    /// and then inserting left a gap where a publish found no subscription;
    /// inserting first would let a publish queue its notification ahead of
    /// the ack. [`publish`](Self::publish) collects its targets under this
    /// lock, so doing both here means a publish either predates the
    /// subscription or finds the ack already queued.
    pub(crate) fn insert_acknowledged(
        &self,
        peer: &Peer,
        id: &RequestId,
        filter: v0728::SubscriptionFilter,
        origin: crate::WatchContext,
        slot: Reserved,
        ack: JsonRpcMessage,
    ) -> Result<(), McpError> {
        self.insert_with(peer, id, filter, origin, move || slot.send(ack))
    }

    fn insert_with(
        &self,
        peer: &Peer,
        id: &RequestId,
        filter: v0728::SubscriptionFilter,
        origin: crate::WatchContext,
        under_lock: impl FnOnce(),
    ) -> Result<(), McpError> {
        let mut live = self.lock();
        let mut draft_by_uri = self.draft_by_uri.lock();
        let mut gone = Vec::new();
        // Reclaim subscriptions whose connection has since closed. `publish`
        // does this too, but a server whose data never changes never publishes,
        // and would otherwise accumulate one entry per client that ever
        // subscribed and went away. Subscribing is where the map grows, so it
        // is also where it shrinks; a closed peer *is* what dead means, so
        // this can never disturb a live subscription. O(n) under a lock, but n
        // is the number of open subscriptions and a listen is a rare event.
        live.retain(|k, sub| {
            let open = sub.peer.is_open();
            if !open {
                for uri in &sub.uris {
                    if let Some(set) = draft_by_uri.get_mut(uri) {
                        set.remove(k);
                        if set.is_empty() {
                            draft_by_uri.remove(uri);
                        }
                    }
                }
                gone.extend(sub.watches());
            }
            open
        });
        let key = (peer.id().as_str().to_owned(), id.clone());
        if !live.contains_key(&key) {
            let per_conn = live.keys().filter(|(conn, _)| conn == &key.0).count();
            if per_conn >= MAX_SUBSCRIPTIONS_PER_CONNECTION {
                drop(draft_by_uri);
                drop(live);
                self.watch(None, gone);
                return Err(McpError::invalid_params(format!(
                    "this connection already holds {MAX_SUBSCRIPTIONS_PER_CONNECTION} active subscriptions"
                )));
            }
        }
        under_lock();
        let new_uris: HashSet<String> = filter.resource_subscriptions.iter().cloned().collect();
        let watching: Vec<String> = new_uris.iter().cloned().collect();
        let subscription = Subscription {
            peer: peer.clone(),
            subscriber: origin.subscriber.clone(),
            uris: new_uris.clone(),
            filter,
        };
        if let Some(replaced) = live.insert(key.clone(), subscription) {
            for uri in &replaced.uris {
                if let Some(set) = draft_by_uri.get_mut(uri) {
                    set.remove(&key);
                    if set.is_empty() {
                        draft_by_uri.remove(uri);
                    }
                }
            }
            gone.extend(replaced.watches());
        }
        for uri in new_uris {
            draft_by_uri.entry(uri).or_default().insert(key.clone());
        }
        drop(draft_by_uri);
        drop(live);
        self.watch(Some((&origin, watching)), gone);
        Ok(())
    }

    /// End `connection`'s subscriptions when `closed` fires: the transport's
    /// [`ConnectionClosed`](turbomcp_core::ConnectionClosed), fired when the
    /// connection, or the HTTP response stream a listen answered on, is gone.
    ///
    /// The subscriptions spec ends a subscription by closing its stream.
    /// Left to the next publish or listen to find the stream closed, the
    /// watches a closed connection held stayed on a server whose data rarely
    /// changes, so its `unwatch_resource` never ran: for a gateway, an
    /// upstream subscription kept open with nobody listening.
    ///
    /// One task per connection awaits the close. It holds the registry, and
    /// so the server's watch hook, until then: a server serving a listen is
    /// still in use, and the serve driver drops its service as the
    /// connection ends, before the task has run.
    pub(crate) fn end_with(self: &Arc<Self>, connection: &str, closed: &CancellationToken) {
        if closed.is_cancelled() {
            self.remove_connection(connection);
            return;
        }
        if !self.awaiting_close.lock().insert(connection.to_owned()) {
            return;
        }
        let registry = Arc::clone(self);
        let (connection, closed) = (connection.to_owned(), closed.clone());
        tokio::spawn(async move {
            closed.cancelled().await;
            registry.awaiting_close.lock().remove(&connection);
            registry.remove_connection(&connection);
        });
    }

    /// Drop every subscription `connection` opened.
    fn remove_connection(&self, connection: &str) {
        let mut gone = Vec::new();
        {
            let mut live = self.lock();
            let mut draft_by_uri = self.draft_by_uri.lock();
            live.retain(|key, sub| {
                if key.0 != connection {
                    return true;
                }
                for uri in &sub.uris {
                    if let Some(set) = draft_by_uri.get_mut(uri) {
                        set.remove(key);
                        if set.is_empty() {
                            draft_by_uri.remove(uri);
                        }
                    }
                }
                gone.extend(sub.watches());
                false
            });
        }
        if !gone.is_empty() {
            self.watch(None, gone);
        }
    }

    /// Drop the subscription opened by `(connection, id)`, if any. Wired to
    /// `notifications/cancelled` referencing the listen request id.
    pub(crate) fn remove(&self, connection: &str, id: &RequestId) -> bool {
        let key = (connection.to_owned(), id.clone());
        let removed = {
            let mut live = self.lock();
            let mut draft_by_uri = self.draft_by_uri.lock();
            let removed = live.remove(&key);
            if let Some(ref sub) = removed {
                for uri in &sub.uris {
                    if let Some(set) = draft_by_uri.get_mut(uri) {
                        set.remove(&key);
                        if set.is_empty() {
                            draft_by_uri.remove(uri);
                        }
                    }
                }
            }
            removed
        };
        match removed {
            Some(sub) => {
                self.watch(None, sub.watches());
                true
            }
            None => false,
        }
    }

    // ---- legacy (2025-11-25) session routes -----------------------------------

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Record (or refresh) where a legacy session's messages can be delivered,
    /// from what the request's transport attached. Called on every legacy
    /// dispatch so the stdio fallback stays current.
    ///
    /// Fast-paths under a shared read lock whenever the route already exists
    /// with the same `Peer` / `SessionStreams` handle, debouncing `last_seen`
    /// timestamp updates to a 1-second window so hot-path calls avoid taking
    /// an exclusive lock or cloning handles.
    pub(crate) fn legacy_touch(&self, session: &str, ext: &Extensions) {
        const TOUCH_DEBOUNCE_MS: u64 = 1_000;
        let peer = ext.get::<Peer>();
        let streams = ext.get::<SessionStreams>();
        {
            let routes = self.read_legacy();
            if let Some(route) = routes.get(session) {
                let streams_unchanged = match (streams, route.streams.as_ref()) {
                    (None, _) => true,
                    (Some(incoming), Some(current)) => current.same_handle(incoming),
                    (Some(_), None) => false,
                };
                // On HTTP (`streams.is_some()`), every POST carries a transient
                // `Peer` that closes as soon as the POST finishes; session
                // publishes ride `route.streams` (GET SSE), so once `streams`
                // is recorded we don't need to swap `route.connection`.
                let peer_unchanged = streams.is_some()
                    || match (peer, route.connection.as_ref()) {
                        (None, _) => true,
                        (Some(incoming), Some(current)) => current.same_handle(incoming),
                        (Some(_), None) => false,
                    };
                if streams_unchanged && peer_unchanged {
                    let now_ms = self.elapsed_ms();
                    let prev = route.last_seen_ms.load(Ordering::Relaxed);
                    if now_ms.saturating_sub(prev) >= TOUCH_DEBOUNCE_MS {
                        route.last_seen_ms.store(now_ms, Ordering::Relaxed);
                    }
                    return;
                }
            }
        }
        let mut gone = Vec::new();
        {
            let mut routes = self.write_legacy();
            self.touch_route(&mut routes, session, ext, &mut gone);
        }
        if !gone.is_empty() {
            self.watch(None, gone);
        }
    }

    /// Bound the legacy route table at the session backend's capacity.
    pub(crate) fn set_route_capacity(&self, capacity: usize) {
        self.route_capacity.store(capacity, Ordering::Relaxed);
    }

    fn route_capacity(&self) -> usize {
        match self.route_capacity.load(Ordering::Relaxed) {
            0 => crate::SessionStore::DEFAULT_CAPACITY,
            n => n,
        }
    }

    /// [`legacy_touch`](Self::legacy_touch) under a lock the caller holds, so
    /// whatever it does to the route next can't race the route's removal (a
    /// `DELETE`, an idle sweep, another session's eviction).
    ///
    /// `None` when the table is full and `session` has no route yet. A route
    /// exists only for a live session and is dropped when it ends, so the
    /// bound (the session store's capacity) is reached only by a backend that
    /// expires sessions without reporting them. Then the new session goes
    /// without notifications rather than pushing out a live one's: evicting
    /// let a flood of `initialize`s silently cut every real session's
    /// `list_changed` and `resources/updated`.
    ///
    /// Any evicted URIs are pushed into `gone` so the caller can invoke
    /// `self.watch(None, gone)` *after* dropping the `legacy` lock.
    fn touch_route<'a>(
        &self,
        routes: &'a mut HashMap<String, LegacyRoute>,
        session: &str,
        ext: &Extensions,
        gone: &mut Vec<(String, Subscriber)>,
    ) -> Option<&'a mut LegacyRoute> {
        let peer = ext.get::<Peer>();
        if !routes.contains_key(session) {
            // A byte pipe carries one session at a time. A new one on the same
            // connection (the client initialized again) replaces the old, whose
            // route would otherwise deliver every notification twice and keep
            // sending updates for URIs the new session never subscribed to.
            if let Some(peer) = peer {
                let mut legacy_by_uri = self.legacy_by_uri.lock();
                routes.retain(|sid, route| {
                    let keep = route.connection.as_ref().map(Peer::id) != Some(peer.id());
                    if !keep {
                        for (uri, subscriber) in route.uris.drain() {
                            if let Some(set) = legacy_by_uri.get_mut(&uri) {
                                set.remove(sid);
                                if set.is_empty() {
                                    legacy_by_uri.remove(&uri);
                                }
                            }
                            gone.push((uri, subscriber));
                        }
                    }
                    keep
                });
            }
            if routes.len() >= self.route_capacity() {
                tracing::warn!(
                    routes = routes.len(),
                    "legacy notification routes at capacity; a new session gets none \
                     (does the session backend report the sessions it expires?)"
                );
                return None;
            }
        }
        let now_ms = self.elapsed_ms();
        let route = routes
            .entry(session.to_owned())
            .or_insert_with(|| LegacyRoute::new(now_ms));
        route.last_seen_ms.store(now_ms, Ordering::Relaxed);
        if let Some(peer) = peer {
            route.connection = Some(peer.clone());
        }
        if let Some(streams) = ext.get::<SessionStreams>() {
            route.streams = Some(streams.clone());
        }
        Some(route)
    }

    /// Legacy `resources/subscribe`: deliver `notifications/resources/updated`
    /// for `uri` to this session, on the strength of the request `origin`
    /// describes.
    ///
    /// # Errors
    /// The session already watches [`MAX_URIS_PER_SESSION`] URIs, or the
    /// route table is full (see [`touch_route`](Self::touch_route)).
    pub(crate) fn legacy_subscribe(
        &self,
        session: &str,
        ext: &Extensions,
        uri: String,
        origin: &RequestContext,
    ) -> Result<(), McpError> {
        let mut gone = Vec::new();
        let added = {
            let mut routes = self.write_legacy();
            let Some(route) = self.touch_route(&mut routes, session, ext, &mut gone) else {
                drop(routes);
                if !gone.is_empty() {
                    self.watch(None, gone);
                }
                return Err(McpError::internal(
                    "no notification route is available for this session",
                ));
            };
            if route.uris.len() >= MAX_URIS_PER_SESSION && !route.uris.contains_key(&uri) {
                drop(routes);
                if !gone.is_empty() {
                    self.watch(None, gone);
                }
                return Err(McpError::invalid_params(format!(
                    "this session already watches {MAX_URIS_PER_SESSION} resources; \
                     unsubscribe from one first"
                )));
            }
            // A session subscribed again keeps its first subscriber: the
            // watch it counted is the one its unsubscribe must end.
            let subscriber = Subscriber::new(
                origin.identity.principal_key(),
                Some(SessionId::from(session)),
            );
            let added = match route.uris.entry(uri.clone()) {
                std::collections::hash_map::Entry::Occupied(_) => None,
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(subscriber.clone());
                    Some(crate::WatchContext::new(origin.clone(), subscriber))
                }
            };
            if added.is_some() {
                self.legacy_by_uri
                    .lock()
                    .entry(uri.clone())
                    .or_default()
                    .insert(session.to_owned());
            }
            added
        };
        match added {
            Some(origin) => self.watch(Some((&origin, vec![uri])), gone),
            None if !gone.is_empty() => self.watch(None, gone),
            None => {}
        }
        Ok(())
    }

    /// Legacy `resources/unsubscribe` (idempotent — unknown URIs are a no-op).
    pub(crate) fn legacy_unsubscribe(&self, session: &str, uri: &str) {
        let removed = {
            let mut routes = self.write_legacy();
            let removed = routes
                .get_mut(session)
                .and_then(|route| route.uris.remove(uri));
            if removed.is_some() {
                let mut by_uri = self.legacy_by_uri.lock();
                if let Some(set) = by_uri.get_mut(uri) {
                    set.remove(session);
                    if set.is_empty() {
                        by_uri.remove(uri);
                    }
                }
            }
            removed
        };
        if let Some(subscriber) = removed {
            self.watch(None, [(uri.to_owned(), subscriber)]);
        }
    }

    /// Drop a legacy session's entire delivery route (every subscribed URI and
    /// its connection binding). Called when the session ends — explicit
    /// termination (`DELETE`) or idle eviction — so a gone session stops
    /// receiving `*_list_changed`/`resources/updated`. Returns whether a route
    /// existed.
    pub(crate) fn legacy_remove(&self, session: &str) -> bool {
        let Some(mut route) = ({
            let mut routes = self.write_legacy();
            let removed = routes.remove(session);
            if let Some(ref r) = removed {
                let mut by_uri = self.legacy_by_uri.lock();
                for uri in r.uris.keys() {
                    if let Some(set) = by_uri.get_mut(uri) {
                        set.remove(session);
                        if set.is_empty() {
                            by_uri.remove(uri);
                        }
                    }
                }
            }
            removed
        }) else {
            return false;
        };
        self.watch(None, route.uris.drain());
        // The session is over, so its `GET` stream has nothing more to
        // carry; left open, it held its connection and a stream slot until
        // the client happened to hang up.
        if let Some(streams) = route.streams {
            streams.close(session);
        }
        true
    }

    // ---- publishing ------------------------------------------------------------

    /// Coalesced `*_list_changed`: the first call in a window schedules one
    /// flush; further calls inside the window are absorbed.
    pub(crate) fn schedule_list_changed(self: &Arc<Self>, kind: ListChangedKind) {
        if self.pending[kind.slot()].swap(true, Ordering::AcqRel) {
            return; // a flush is already scheduled
        }
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(COALESCE_WINDOW_MS)).await;
            registry.pending[kind.slot()].store(false, Ordering::Release);
            registry
                .publish(kind.method(), None, |sub| kind.wants(&sub.filter))
                .await;
            // Legacy has no opt-in filter: every live session gets it (the
            // advertised `listChanged` capability is the contract).
            registry.publish_legacy(kind.method(), None, |_| true).await;
        });
    }

    /// Immediate `notifications/resources/updated` to every subscription that
    /// listed `uri` (draft filters and legacy `resources/subscribe` alike),
    /// using the inverted URI indices for O(subscribers_of_uri) fan-out.
    pub(crate) async fn publish_resource_updated(&self, uri: &str) {
        self.publish_resource_updated_to(uri, |_| true).await;
    }

    /// [`publish_resource_updated`](Self::publish_resource_updated), to the
    /// subscriptions whose subscriber passes `to` only.
    pub(crate) async fn publish_resource_updated_to(
        &self,
        uri: &str,
        to: impl Fn(&Subscriber) -> bool,
    ) {
        let draft_targets: Vec<(String, RequestId, Peer)> = {
            let live = self.lock();
            let by_uri = self.draft_by_uri.lock();
            by_uri
                .get(uri)
                .map(|keys| {
                    keys.iter()
                        .filter_map(|k| {
                            live.get(k)
                                .filter(|sub| to(&sub.subscriber))
                                .map(|sub| (k.0.clone(), k.1.clone(), sub.peer.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for (connection, id, peer) in draft_targets {
            let note = subscription_notification(
                methods::notification::RESOURCES_UPDATED,
                &id,
                Some(("uri", json!(uri))),
            );
            if peer.offer(note) == Delivery::Closed {
                self.remove(&connection, &id);
            }
        }

        let legacy_targets: Vec<Peer> = {
            let routes = self.read_legacy();
            let by_uri = self.legacy_by_uri.lock();
            by_uri
                .get(uri)
                .map(|sessions| {
                    sessions
                        .iter()
                        .filter_map(|sid| {
                            routes
                                .get(sid)
                                .filter(|r| r.uris.get(uri).is_some_and(&to))
                                .and_then(|r| r.peer(sid))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        for peer in legacy_targets {
            let note = JsonRpcNotification::new(
                methods::notification::RESOURCES_UPDATED,
                Some(json!({ "uri": uri })),
            );
            peer.offer(note.into());
        }
    }

    /// Deliver `method` to every legacy session whose route passes `wants`,
    /// on the legacy wire (no `subscriptionId` — the old protocol has none).
    async fn publish_legacy(
        &self,
        method: &str,
        extra: Option<(&str, Value)>,
        wants: impl Fn(&LegacyRoute) -> bool,
    ) {
        // No stream right now is not a reason to drop the route: an HTTP
        // client may reconnect its `GET`.
        let targets: Vec<Peer> = self
            .read_legacy()
            .iter()
            .filter(|(_, route)| wants(route))
            .filter_map(|(session, route)| route.peer(session))
            .collect();

        for peer in targets {
            let params = extra
                .as_ref()
                .map(|(key, value)| json!({ *key: value.clone() }));
            let note = JsonRpcNotification::new(method, params);
            // Never waits on one session: see `Peer::offer`.
            peer.offer(note.into());
        }
    }

    /// Deliver `method` to every subscription that passes `wants`,
    /// stamping each copy with its subscription id. Subscriptions whose
    /// connection is gone are pruned.
    async fn publish(
        &self,
        method: &str,
        extra: Option<(&str, Value)>,
        wants: impl Fn(&Subscription) -> bool,
    ) {
        let targets: Vec<(String, RequestId, Peer)> = self
            .lock()
            .iter()
            .filter(|(_, sub)| wants(sub))
            .map(|((conn, id), sub)| (conn.clone(), id.clone(), sub.peer.clone()))
            .collect();

        for (connection, id, peer) in targets {
            let note = subscription_notification(method, &id, extra.clone());
            // Never waits on one subscriber: see `Peer::offer`.
            if peer.offer(note) == Delivery::Closed {
                self.remove(&connection, &id);
            }
        }
    }

    /// Drop every live draft subscription at graceful teardown, answering each
    /// listen request with the `SubscriptionsListenResult` envelope that ends
    /// its stream.
    ///
    /// The 2026-07-28 RC had deleted that envelope, leaving a stream with no
    /// defined ending but the transport closing under it; the frozen spec
    /// restored it for exactly this case — "sent only when the server tears
    /// the subscription down". An *abrupt* close still carries no response, so
    /// delivery is best-effort: a connection whose writer is already gone is
    /// simply dropped.
    pub(crate) async fn close_all(&self, connection: Option<&str>) {
        // Take the targets and forget them under the lock — it must not be
        // held across an await, and a subscription being torn down must stop
        // receiving notifications either way.
        let mut gone = Vec::new();
        let targets: Vec<(RequestId, Peer)> = {
            let mut live = self.lock();
            let mut draft_by_uri = self.draft_by_uri.lock();
            let closing: Vec<(String, RequestId)> = live
                .keys()
                .filter(|(conn, _)| connection.is_none_or(|only| conn == only))
                .cloned()
                .collect();
            closing
                .into_iter()
                .filter_map(|key| {
                    let sub = live.remove(&key)?;
                    for uri in &sub.uris {
                        if let Some(set) = draft_by_uri.get_mut(uri) {
                            set.remove(&key);
                            if set.is_empty() {
                                draft_by_uri.remove(uri);
                            }
                        }
                    }
                    gone.extend(sub.watches());
                    Some((key.1, sub.peer))
                })
                .collect()
        };
        self.watch(None, gone);
        for (id, peer) in targets {
            let result = json!({
                "resultType": turbomcp_protocol::neutral::result_type::COMPLETE,
                "_meta": { meta::keys::SUBSCRIPTION_ID: subscription_id_value(&id) },
            });
            // Non-blocking `offer` prevents one stalled/unreading peer from
            // head-of-line blocking shutdown notifications to every other
            // healthy subscriber.
            let _ = peer.offer(turbomcp_core::JsonRpcResponse::success(id, result).into());
        }
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, HashMap<(String, RequestId), Subscription>> {
        self.inner.lock()
    }

    fn read_legacy(&self) -> parking_lot::RwLockReadGuard<'_, HashMap<String, LegacyRoute>> {
        self.legacy.read()
    }

    fn write_legacy(&self) -> parking_lot::RwLockWriteGuard<'_, HashMap<String, LegacyRoute>> {
        self.legacy.write()
    }
}

/// Where a request's server→client messages go (inline requests, progress,
/// log lines): the originating request's own stream first (its POST SSE
/// response on HTTP, the pipe on stdio), per the transports spec's SHOULD; then,
/// on the legacy wires only, the session's `GET` stream (a MAY). The draft
/// forbids delivering request-scoped messages on any stream but the request's
/// own, so a draft route has no fallback.
#[derive(Clone, Default, Debug)]
pub(crate) struct Route {
    peer: Option<Peer>,
    session: Option<(SessionStreams, SessionId)>,
    lifetime: Option<CancellationToken>,
    /// The request's time limit, stopped while it waits on its client.
    clock: Option<crate::clock::CallClock>,
}

/// How long a request's notifications may be sent: from dispatch until it is
/// answered, or, for a call that becomes a `2025-11-25` task, until the task
/// ends. Fired, it closes every [`Route`] built under it, so a handler that
/// keeps a progress reporter or log sender in a spawned task can't go on
/// sending after the request is over ("progress notifications MUST stop
/// after completion"), which on the legacy wires would otherwise fall back to
/// the session's `GET` stream.
#[derive(Clone, Debug)]
pub(crate) struct RequestLifetime(pub(crate) CancellationToken);

impl RequestLifetime {
    /// A new lifetime and the guard that ends it on drop, whichever way the
    /// work it covers finishes (answered, cancelled, panicked, dropped).
    pub(crate) fn start() -> (Self, LifetimeEnd) {
        let token = CancellationToken::new();
        (Self(token.clone()), LifetimeEnd(token))
    }
}

/// Ends a [`RequestLifetime`] when dropped.
pub(crate) struct LifetimeEnd(CancellationToken);

impl Drop for LifetimeEnd {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Route {
    /// The route for a request, from what its transport attached.
    pub(crate) fn for_request(ext: &Extensions, session_fallback: bool) -> Self {
        let session = session_fallback
            .then(|| {
                ext.get::<SessionStreams>()
                    .cloned()
                    .zip(ext.get::<SessionId>().cloned())
            })
            .flatten();
        Self {
            peer: ext.get::<Peer>().cloned(),
            session,
            lifetime: ext.get::<RequestLifetime>().map(|l| l.0.clone()),
            clock: ext.get::<crate::clock::CallClock>().cloned(),
        }
    }

    /// A route to exactly `peer` (tests).
    #[cfg(test)]
    pub(crate) fn to(peer: Peer) -> Self {
        Self {
            peer: Some(peer),
            session: None,
            lifetime: None,
            clock: None,
        }
    }

    /// This route, closed when `lifetime` fires (tests).
    #[cfg(test)]
    pub(crate) fn until(mut self, lifetime: CancellationToken) -> Self {
        self.lifetime = Some(lifetime);
        self
    }

    /// Who a request sent along this route went to: the session, else the
    /// connection. What [`PendingRequests`](crate::mrtr::PendingRequests)
    /// checks an answer against.
    pub(crate) fn scope(&self) -> Option<String> {
        self.session
            .as_ref()
            .map(|(_, session)| session.as_str().to_owned())
            .or_else(|| self.peer.as_ref().map(|p| p.id().as_str().to_owned()))
    }

    /// Stop the request's time limit while it waits on its client, until
    /// the returned guard drops.
    pub(crate) fn waiting_on_client(&self) -> Option<crate::clock::Stopped> {
        self.clock.as_ref().map(crate::clock::CallClock::stop)
    }

    /// The live stream to write to right now, if any.
    pub(crate) fn peer(&self) -> Option<Peer> {
        if self
            .lifetime
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return None;
        }
        if let Some(peer) = self.peer.clone().filter(Peer::is_open) {
            return Some(peer);
        }
        let fallback = self
            .session
            .as_ref()
            .and_then(|(streams, session)| streams.get(session.as_str()));
        if fallback.is_some() {
            tracing::warn!(
                had_originating_peer = self.peer.is_some(),
                "originating request stream unavailable; falling back to legacy session GET stream \
                 for request-associated server message"
            );
        }
        fallback
    }
}

/// The `_meta.subscriptionId` value for a listen request id: the JSON-RPC ID
/// **verbatim** (string or number — the spec pins the value to the ID itself,
/// never a stringified copy).
pub(crate) fn subscription_id_value(id: &RequestId) -> Value {
    match id {
        RequestId::Number(n) => json!(n),
        RequestId::String(s) => json!(s),
    }
}

/// Build one stream notification, stamped with its subscription id.
fn subscription_notification(
    method: &str,
    id: &RequestId,
    extra: Option<(&str, Value)>,
) -> JsonRpcMessage {
    let mut params = serde_json::Map::new();
    params.insert(
        "_meta".to_owned(),
        json!({ meta::keys::SUBSCRIPTION_ID: subscription_id_value(id) }),
    );
    if let Some((key, value)) = extra {
        params.insert(key.to_owned(), value);
    }
    JsonRpcNotification::new(method, Some(Value::Object(params))).into()
}

/// Publishes server-side change events to every live subscription. Cheap to
/// clone; obtained from
/// [`VersionDispatcher::notifier`](crate::VersionDispatcher::notifier).
///
/// `*_list_changed` events are coalesced (bursts collapse into one
/// notification); `resource_updated` is delivered immediately, with the
/// writer's backpressure applied.
#[derive(Clone)]
pub struct ServerNotifier {
    subs: Arc<SubscriptionRegistry>,
    /// Which list capabilities the server advertises, by [`ListChangedKind`]
    /// slot. Announcing a change to one it never advertised would send a
    /// legacy session a notification for a capability it was told does not
    /// exist.
    advertised: [bool; 3],
    /// Where changes go to reach every replica, when one is installed.
    bus: Option<crate::bus::Installed>,
}

impl core::fmt::Debug for ServerNotifier {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ServerNotifier")
            .field("subscriptions", &self.subs.lock().len())
            .finish_non_exhaustive()
    }
}

impl ServerNotifier {
    pub(crate) fn new(
        subs: Arc<SubscriptionRegistry>,
        advertised: [bool; 3],
        bus: Option<crate::bus::Installed>,
    ) -> Self {
        if let Some(bus) = &bus {
            bus.start(&subs, advertised);
        }
        Self {
            subs,
            advertised,
            bus,
        }
    }

    /// Publish `change` to the bus, or, without one (or when publishing
    /// fails), deliver it here.
    async fn announce(&self, change: crate::bus::Change) {
        if let Some(installed) = &self.bus {
            installed.start(&self.subs, self.advertised);
            match installed.bus.publish(change.clone()).await {
                Ok(()) => return,
                Err(e) => tracing::warn!(
                    error = %e,
                    "could not publish a change; delivering it on this replica only"
                ),
            }
        }
        deliver(&self.subs, self.advertised, change).await;
    }

    fn list_changed(&self, kind: ListChangedKind) {
        if self.bus.is_none() {
            deliver_list_changed(&self.subs, self.advertised, kind);
            return;
        }
        // Coalesce bursts inside `COALESCE_WINDOW_MS` before publishing to the
        // shared bus so bulk mutations don't flood cross-replica transports.
        if self.subs.bus_pending[kind.slot()].swap(true, Ordering::AcqRel) {
            return;
        }
        let notifier = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(COALESCE_WINDOW_MS)).await;
            notifier.subs.bus_pending[kind.slot()].store(false, Ordering::Release);
            notifier.announce(kind.change()).await;
        });
    }

    /// The tool list changed (`notifications/tools/list_changed`). A no-op on
    /// a server without tools.
    pub fn tools_list_changed(&self) {
        self.list_changed(ListChangedKind::Tools);
    }

    /// The resource list changed (`notifications/resources/list_changed`). A
    /// no-op on a server without resources.
    pub fn resources_list_changed(&self) {
        self.list_changed(ListChangedKind::Resources);
    }

    /// The prompt list changed (`notifications/prompts/list_changed`). A no-op
    /// on a server without prompts.
    pub fn prompts_list_changed(&self) {
        self.list_changed(ListChangedKind::Prompts);
    }

    /// `uri`'s content changed (`notifications/resources/updated`), delivered
    /// to every subscription that listed it.
    pub async fn resource_updated(&self, uri: &str) {
        self.announce(crate::bus::Change::resource_updated(uri.to_owned()))
            .await;
    }

    /// `uri`'s content changed for some of its subscribers only: those `to`
    /// passes. For a change that isn't everyone's to hear, such as one a
    /// gateway heard on a connection it keeps for one caller.
    ///
    /// Delivered on this server only, never through a
    /// [`NotificationBus`](crate::bus::NotificationBus): a subscriber is
    /// known to the replica it subscribed on, and that replica's
    /// [`watch_resource`](crate::WithResources::watch_resource) is the one
    /// that started watching for it.
    pub async fn resource_updated_to(&self, uri: &str, to: impl Fn(&Subscriber) -> bool) {
        self.subs.publish_resource_updated_to(uri, to).await;
    }
}

/// Hand `change` to the subscriptions `subs` holds.
pub(crate) async fn deliver(
    subs: &Arc<SubscriptionRegistry>,
    advertised: [bool; 3],
    change: crate::bus::Change,
) {
    use crate::bus::Change;
    let kind = match change {
        Change::ToolsListChanged => ListChangedKind::Tools,
        Change::ResourcesListChanged => ListChangedKind::Resources,
        Change::PromptsListChanged => ListChangedKind::Prompts,
        Change::ResourceUpdated { uri } => {
            subs.publish_resource_updated(&uri).await;
            return;
        }
    };
    deliver_list_changed(subs, advertised, kind);
}

fn deliver_list_changed(
    subs: &Arc<SubscriptionRegistry>,
    advertised: [bool; 3],
    kind: ListChangedKind,
) {
    if advertised[kind.slot()] {
        subs.schedule_list_changed(kind);
    } else {
        tracing::debug!(
            ?kind,
            "list changed for a capability this server does not have"
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use turbomcp_core::McpErrorKind;

    /// A request with no identity, for a subscription whose caller doesn't
    /// matter.
    pub(crate) fn anyone() -> crate::WatchContext {
        crate::WatchContext::of(&caller(None))
    }

    /// A request by `name` (anonymous for `None`).
    fn caller(name: Option<&str>) -> RequestContext {
        let mut ctx = RequestContext::new(turbomcp_core::ProtocolVersion::V2026_07_28);
        if let Some(name) = name {
            ctx.identity = turbomcp_core::Identity::bearer(name, turbomcp_core::Claims::default());
        }
        ctx
    }

    /// `name`'s principal key.
    fn principal(name: &str) -> Option<String> {
        caller(Some(name)).identity.principal_key()
    }

    fn filter(tools: bool, uris: &[&str]) -> v0728::SubscriptionFilter {
        v0728::SubscriptionFilter {
            tools_list_changed: tools.then_some(true),
            resources_list_changed: None,
            prompts_list_changed: None,
            resource_subscriptions: uris.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn the_acknowledgement_is_queued_with_the_subscription() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("ack-test-conn", &tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        let ack = JsonRpcNotification::new("notifications/subscriptions/acknowledged", None);
        let slot = peer.reserve().await.unwrap();
        reg.insert_acknowledged(
            &peer,
            &RequestId::from(1i64),
            filter(false, &["file://a"]),
            anyone(),
            slot,
            ack.into(),
        )
        .unwrap();
        reg.publish_resource_updated("file://a").await;
        let methods: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                JsonRpcMessage::Notification(n) => Some(n.method),
                _ => None,
            })
            .collect();
        assert_eq!(
            methods,
            [
                "notifications/subscriptions/acknowledged",
                "notifications/resources/updated"
            ]
        );
    }

    #[tokio::test]
    async fn publish_respects_filters_and_stamps_subscription_id() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("sub-test-conn", &tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        reg.insert(&peer, &RequestId::from(1i64), filter(true, &["file://a"]));
        reg.insert(&peer, &RequestId::from(2i64), filter(false, &[]));

        reg.publish_resource_updated("file://a").await;
        reg.publish(methods::notification::TOOLS_LIST_CHANGED, None, |sub| {
            sub.filter.tools_list_changed == Some(true)
        })
        .await;

        let mut methods_seen = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            let JsonRpcMessage::Notification(n) = msg else {
                panic!("expected notification");
            };
            let meta = &n.params.as_ref().unwrap()["_meta"];
            assert_eq!(
                meta[meta::keys::SUBSCRIPTION_ID],
                json!(1),
                "only subscription 1 opted in to anything — and the id rides verbatim (a number, not \"1\")"
            );
            methods_seen.push(n.method);
        }
        assert_eq!(
            methods_seen,
            vec![
                methods::notification::RESOURCES_UPDATED.to_owned(),
                methods::notification::TOOLS_LIST_CHANGED.to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn close_all_answers_every_subscription_and_clears() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("close-conn", &tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        reg.insert(&peer, &RequestId::from(7i64), filter(true, &[]));
        reg.insert(
            &peer,
            &RequestId::String("listen-a".into()),
            filter(true, &[]),
        );

        reg.close_all(None).await;

        // Each listen request is answered with the frozen `2026-07-28` closing
        // envelope: `resultType: complete` plus the subscription id, carried on
        // a response to the listen request's own id.
        let mut closed = Vec::new();
        while let Ok(JsonRpcMessage::Response(r)) = rx.try_recv() {
            let result = r.result.expect("a result");
            let id = r.id.expect("correlated to the listen request");
            assert_eq!(result["resultType"], "complete");
            assert_eq!(
                result["_meta"]["io.modelcontextprotocol/subscriptionId"],
                subscription_id_value(&id)
            );
            closed.push(id);
        }
        assert_eq!(closed.len(), 2, "every live subscription is answered");
        assert!(closed.contains(&RequestId::from(7i64)));
        assert!(closed.contains(&RequestId::String("listen-a".into())));

        // The registry is empty: a publish reaches nobody.
        reg.publish(methods::notification::TOOLS_LIST_CHANGED, None, |_| true)
            .await;
        assert!(rx.try_recv().is_err(), "no subscriptions remain");
    }

    #[tokio::test]
    async fn dead_connections_are_pruned_on_publish() {
        let reg = Arc::new(SubscriptionRegistry::default());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let gone = Peer::new("never-registered", &tx);
        drop(tx);
        reg.insert(&gone, &RequestId::from(1i64), filter(true, &[]));
        reg.publish(methods::notification::TOOLS_LIST_CHANGED, None, |_| true)
            .await;
        assert!(
            !reg.remove("never-registered", &RequestId::from(1i64)),
            "publish should have pruned the dead subscription"
        );
    }

    /// Pruning only on publish leaves a server whose data never changes with
    /// nothing to reclaim on: clients that subscribe and vanish accumulate.
    /// Subscribing is itself the moment the map grows, so it is also where the
    /// dead entries go — no live subscription is ever disturbed, because a
    /// closed peer is what "dead" means here.
    #[tokio::test]
    async fn subscribing_reclaims_the_connections_that_have_since_gone() {
        let reg = Arc::new(SubscriptionRegistry::default());
        for i in 0..50 {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let gone = Peer::new(format!("gone-{i}"), &tx);
            reg.insert(&gone, &RequestId::from(i64::from(i)), filter(true, &[]));
        }

        // One live subscriber, arriving after the others have gone.
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("still-here", &tx);
        reg.insert(&peer, &RequestId::from(99i64), filter(true, &[]));

        assert_eq!(
            reg.lock().len(),
            1,
            "50 subscriptions whose writers are gone must not outlive them"
        );
        assert!(
            reg.remove("still-here", &RequestId::from(99i64)),
            "the live subscription survives the sweep"
        );
    }

    /// No server-wide count to fill: the transports already bound the
    /// connections a client opens (on HTTP each listen holds a stream from
    /// the per-client stream budget), so one client holding its share can't
    /// refuse everyone else's subscriptions. One connection is still held to
    /// its own limit.
    #[tokio::test]
    async fn one_client_cannot_fill_the_server() {
        let reg = Arc::new(SubscriptionRegistry::default());
        // A peer is open while its channel is: hold both ends.
        let mut open = Vec::new();
        for c in 0..65 {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let peer = Peer::new(format!("conn-{c}"), &tx);
            for i in 0..MAX_SUBSCRIPTIONS_PER_CONNECTION {
                let id = RequestId::from(i64::try_from(i).unwrap());
                reg.insert_with(&peer, &id, filter(true, &[]), anyone(), || {})
                    .unwrap_or_else(|e| panic!("conn-{c} subscription {i}: {e}"));
            }
            if c == 0 {
                let over = RequestId::from(i64::MAX);
                let refused = reg
                    .insert_with(&peer, &over, filter(true, &[]), anyone(), || {})
                    .expect_err("one connection is held to its limit");
                assert!(
                    matches!(refused.kind(), McpErrorKind::InvalidParams),
                    "{refused:?}"
                );
            }
            open.push((tx, rx));
        }
        assert_eq!(reg.lock().len(), 65 * MAX_SUBSCRIPTIONS_PER_CONNECTION);
    }

    #[tokio::test]
    async fn list_changed_bursts_coalesce_into_one_notification() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("coalesce-conn", &tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        reg.insert(&peer, &RequestId::from(1i64), filter(true, &[]));

        let notifier = ServerNotifier::new(Arc::clone(&reg), [true; 3], None);
        for _ in 0..5 {
            notifier.tools_list_changed();
        }
        tokio::time::sleep(Duration::from_millis(COALESCE_WINDOW_MS * 3)).await;

        let first = rx.try_recv().expect("one coalesced notification");
        assert!(matches!(
            first,
            JsonRpcMessage::Notification(n) if n.method == methods::notification::TOOLS_LIST_CHANGED
        ));
        assert!(rx.try_recv().is_err(), "the burst coalesced into one");
    }

    /// One subscriber that stops reading used to stall delivery to every other
    /// one, and park the task that published, because each send waited for
    /// room in that subscriber's queue.
    #[tokio::test]
    async fn a_subscriber_that_stops_reading_does_not_stall_the_rest() {
        let (stuck_tx, _stuck_rx) = tokio::sync::mpsc::channel(1);
        let (live_tx, mut live_rx) = tokio::sync::mpsc::channel(8);
        let stuck = Peer::new("stalled-reader", &stuck_tx);
        let live = Peer::new("live-reader", &live_tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        reg.insert(&stuck, &RequestId::from(1i64), filter(false, &["x"]));
        reg.insert(&live, &RequestId::from(2i64), filter(false, &["x"]));

        let notifier = ServerNotifier::new(Arc::clone(&reg), [true; 3], None);
        tokio::time::timeout(Duration::from_secs(1), async {
            for _ in 0..3 {
                notifier.resource_updated("x").await;
            }
        })
        .await
        .expect("publishing must not wait on the stalled reader");
        for _ in 0..3 {
            assert!(
                live_rx.try_recv().is_ok(),
                "the live reader got every update"
            );
        }
        assert_eq!(reg.lock().len(), 2, "a slow reader is not unsubscribed");
    }

    /// The server hears when a subscriber starts watching a URI and when it
    /// stops, however many of its own subscriptions watch it in between,
    /// and each subscriber apart.
    #[tokio::test]
    async fn each_subscriber_is_heard_once_per_uri() {
        let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let reg = SubscriptionRegistry::default();
        let seen = Arc::clone(&events);
        reg.set_watcher(Watcher::new(Arc::new(move |event: WatchEvent| {
            seen.lock().push(match event {
                WatchEvent::Start(ctx, uri) => (ctx.subscriber, uri, true),
                WatchEvent::Stop(subscriber, uri) => (subscriber, uri, false),
            });
            None
        })));
        let alice = || principal("alice");
        let ext = Extensions::new();
        reg.legacy_subscribe("a", &ext, "mem://x".into(), &caller(Some("alice")))
            .unwrap();
        reg.legacy_subscribe("b", &ext, "mem://x".into(), &caller(None))
            .unwrap();
        reg.legacy_subscribe("a", &ext, "mem://x".into(), &caller(Some("alice")))
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("listener", &tx);
        let listening = Subscriber::new(alice(), None);
        for id in [1i64, 2] {
            reg.insert_with(
                &peer,
                &RequestId::from(id),
                filter(false, &["mem://x"]),
                crate::WatchContext::new(caller(Some("alice")), listening.clone()),
                || {},
            )
            .unwrap();
        }
        reg.legacy_unsubscribe("a", "mem://x");
        assert!(reg.legacy_remove("b"));
        assert!(reg.remove("listener", &RequestId::from(1i64)));
        assert!(reg.remove("listener", &RequestId::from(2i64)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let on = |principal: Option<String>, session: Option<&str>| {
            Subscriber::new(principal, session.map(SessionId::from))
        };
        let x = || "mem://x".to_owned();
        assert_eq!(
            *events.lock(),
            vec![
                (on(alice(), Some("a")), x(), true),
                (on(None, Some("b")), x(), true),
                (listening.clone(), x(), true),
                (on(alice(), Some("a")), x(), false),
                (on(None, Some("b")), x(), false),
                (listening, x(), false),
            ]
        );
    }

    /// An update for some subscribers reaches only them, on either kind of
    /// subscription.
    #[tokio::test]
    async fn an_update_for_one_subscriber_reaches_only_it() {
        let reg = SubscriptionRegistry::default();
        let (alice_tx, mut alice_rx) = tokio::sync::mpsc::channel(8);
        let (bob_tx, mut bob_rx) = tokio::sync::mpsc::channel(8);
        let alice_peer = Peer::new("alice-conn", &alice_tx);
        let bob_peer = Peer::new("bob-conn", &bob_tx);
        reg.legacy_subscribe(
            "alice-session",
            &Extensions::new().with(alice_peer.clone()),
            "mem://x".into(),
            &caller(Some("alice")),
        )
        .unwrap();
        reg.insert_with(
            &bob_peer,
            &RequestId::from(1i64),
            filter(false, &["mem://x"]),
            crate::WatchContext::of(&caller(Some("bob"))),
            || {},
        )
        .unwrap();
        for name in ["alice", "bob"] {
            let key = principal(name);
            reg.publish_resource_updated_to("mem://x", |s| s.principal == key)
                .await;
        }
        reg.publish_resource_updated_to("mem://x", |s| s.principal.is_none())
            .await;
        let count = |rx: &mut tokio::sync::mpsc::Receiver<JsonRpcMessage>| {
            std::iter::from_fn(|| rx.try_recv().ok()).count()
        };
        assert_eq!(count(&mut alice_rx), 1, "alice hears her own update only");
        assert_eq!(count(&mut bob_rx), 1, "bob hears his own update only");
    }

    /// A full route table turns a new session away instead of evicting a
    /// live one's route, which silently cut that session's notifications.
    #[test]
    fn a_full_route_table_refuses_rather_than_evicts() {
        let reg = SubscriptionRegistry::default();
        reg.set_route_capacity(2);
        reg.legacy_subscribe("a", &Extensions::new(), "mem://a".into(), &caller(None))
            .unwrap();
        reg.legacy_touch("b", &Extensions::new());
        reg.legacy_touch("c", &Extensions::new());
        assert!(
            reg.legacy_subscribe("d", &Extensions::new(), "mem://d".into(), &caller(None))
                .is_err()
        );
        let routes = reg.read_legacy();
        assert_eq!(routes.len(), 2);
        assert!(
            routes["a"].uris.contains_key("mem://a"),
            "a's subscription survived"
        );
        assert!(!routes.contains_key("c"));
    }

    #[tokio::test]
    async fn watcher_recovers_from_sync_and_async_hook_panics() {
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let reg = SubscriptionRegistry::default();
        reg.set_watcher(Watcher::new(Arc::new(move |event| {
            let uri = match event {
                WatchEvent::Start(_, uri) => uri,
                WatchEvent::Stop(_, _) => return None,
            };
            if uri == "mem://sync-panic" {
                panic!("sync watcher hook boom");
            }
            let done_tx = done_tx.clone();
            Some(Box::pin(async move {
                if uri == "mem://async-panic" {
                    panic!("async watcher hook boom");
                }
                let _ = done_tx.send(uri);
            }))
        })));

        reg.legacy_subscribe(
            "s",
            &Extensions::new(),
            "mem://sync-panic".into(),
            &caller(None),
        )
        .unwrap();
        reg.legacy_subscribe(
            "s",
            &Extensions::new(),
            "mem://async-panic".into(),
            &caller(None),
        )
        .unwrap();
        reg.legacy_subscribe(
            "s",
            &Extensions::new(),
            "mem://healthy".into(),
            &caller(None),
        )
        .unwrap();

        let delivered = tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .expect("watcher task must survive earlier panics")
            .expect("healthy watch event must still run");
        assert_eq!(delivered, "mem://healthy");
    }

    #[tokio::test]
    async fn legacy_touch_reuses_unchanged_peer_and_refreshes_on_new_peer() {
        let reg = SubscriptionRegistry::default();
        let (tx1, mut rx1) = tokio::sync::mpsc::channel(8);
        let peer1 = Peer::new("conn-1", &tx1);
        let ext1 = Extensions::new().with(peer1.clone());

        reg.legacy_touch("sess", &ext1);
        // Repeated touch with the same handle hits the read-lock fast path.
        reg.legacy_touch("sess", &ext1);
        reg.publish_legacy(methods::notification::TOOLS_LIST_CHANGED, None, |_| true)
            .await;
        assert!(rx1.try_recv().is_ok());

        // Switching to a new peer handle takes the write path and updates routing.
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(8);
        let peer2 = Peer::new("conn-2", &tx2);
        let ext2 = Extensions::new().with(peer2);
        reg.legacy_touch("sess", &ext2);
        reg.publish_legacy(methods::notification::TOOLS_LIST_CHANGED, None, |_| true)
            .await;
        assert!(rx2.try_recv().is_ok());
        assert!(rx1.try_recv().is_err());
    }

    #[tokio::test]
    async fn announcing_an_unadvertised_capability_sends_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("tools-only-conn", &tx);
        let reg = Arc::new(SubscriptionRegistry::default());
        reg.legacy_touch("sess", &Extensions::new().with(peer.clone()));

        let notifier = ServerNotifier::new(Arc::clone(&reg), [true, false, false], None);
        notifier.resources_list_changed();
        notifier.prompts_list_changed();
        tokio::time::sleep(Duration::from_millis(COALESCE_WINDOW_MS * 3)).await;
        assert!(
            rx.try_recv().is_err(),
            "nothing for capabilities not advertised"
        );

        notifier.tools_list_changed();
        tokio::time::sleep(Duration::from_millis(COALESCE_WINDOW_MS * 3)).await;
        assert!(rx.try_recv().is_ok());
    }
}
