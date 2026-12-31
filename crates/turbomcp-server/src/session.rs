//! Legacy (`2025-11-25`) session state — the stateful half of the dual-stack
//! server. Sessions are a service-layer concern, not a transport one.
//!
//! The store itself is transport-agnostic: it maps an opaque session id to the
//! state negotiated at `initialize`. *Who mints the id* is the transport's
//! business (the HTTP runner derives it for the `Mcp-Session-Id` header; the
//! stdio [`LegacySessionAdapter`] mints one per connection) — the id reaches
//! the dispatcher as a [`SessionId`](turbomcp_core::SessionId) attached to the
//! request.
//!
//! The dispatcher reaches session state only through the [`SessionBackend`]
//! trait, so the storage is pluggable (`ServerBuilder::with_session_backend`).
//! [`SessionStore`] is the bundled in-memory backend and the default. A
//! backend outside the process (Redis, …) stores [`SessionState`], which
//! serializes, and builds it back with [`SessionState::new`].
//!
//! A shared store is not by itself enough to spread one `2025-11-25` session
//! across replicas: inline elicitation and sampling answers, cancellation and
//! progress are routed through the process that started the request, so the
//! legacy wire needs sticky routing on `Mcp-Session-Id`. `2026-07-28` has no
//! sessions (see `docs/DEPLOYMENT.md`).
//!
//! [`LegacySessionAdapter`]: crate::LegacySessionAdapter

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use moka::notification::RemovalCause;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use turbomcp_core::{Implementation, LogLevel, ProtocolVersion, SessionId};
use turbomcp_service::ProtocolError;

/// What `initialize` negotiated for one session.
///
/// Serializable, so a backend outside the process can store it and build it
/// back; construct one with [`new`](Self::new).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionState {
    /// Issuer-and-subject key of the creating principal. `None` binds this
    /// session to anonymous callers, never to the next authenticated caller.
    pub owner: Option<String>,
    /// The protocol version the server answered with.
    pub version: ProtocolVersion,
    /// The client's `clientInfo`, shared with every request's context.
    pub client_info: Arc<Implementation>,
    /// The client's declared capabilities (kept as raw JSON; the dispatcher
    /// shares it with every request as
    /// [`turbomcp_core::RequestContext::client_capabilities`]).
    pub client_capabilities: Arc<Value>,
    /// The minimum severity the client opted into via `logging/setLevel`.
    /// `None` ⇒ no opt-in yet ⇒ this server sends no `notifications/message`
    /// (the spec leaves un-opted behavior to the server; we choose opt-in).
    pub log_level: Option<LogLevel>,
    /// When `initialize` created it, for the session's duration. Wall-clock,
    /// so a session a shared backend hands to another replica keeps it.
    #[serde(default = "SystemTime::now")]
    pub created_at: SystemTime,
    /// The client's network address at `initialize` (after trusted-proxy
    /// resolution), when the transport has one. `None` over a pipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_address: Option<String>,
    /// The `network.protocol.name` of the connection `initialize` arrived on
    /// (`http`, `websocket`), when it had one. `None` over a pipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_protocol: Option<String>,
    /// Whether the client has sent `notifications/initialized` to complete the
    /// stateful handshake.
    #[serde(default)]
    pub initialized: bool,
}

impl SessionState {
    /// What `initialize` agreed on: an anonymous session at `version` with no
    /// log level chosen yet.
    #[must_use]
    pub fn new(
        version: ProtocolVersion,
        client_info: impl Into<Arc<Implementation>>,
        client_capabilities: impl Into<Arc<Value>>,
    ) -> Self {
        Self {
            owner: None,
            version,
            client_info: client_info.into(),
            client_capabilities: client_capabilities.into(),
            log_level: None,
            created_at: SystemTime::now(),
            peer_address: None,
            network_protocol: None,
            initialized: false,
        }
    }

    /// How long ago `initialize` created it.
    #[must_use]
    pub fn age(&self) -> Duration {
        self.created_at.elapsed().unwrap_or_default()
    }

    /// Bind the session to the principal that created it (an issuer-and-subject
    /// key; `None` is anonymous).
    #[must_use]
    pub fn with_owner(mut self, owner: Option<String>) -> Self {
        self.owner = owner;
        self
    }

    /// Set the `logging/setLevel` choice.
    #[must_use]
    pub fn with_log_level(mut self, level: Option<LogLevel>) -> Self {
        self.log_level = level;
        self
    }

    /// Record the client's network address.
    #[must_use]
    pub fn with_peer_address(mut self, address: Option<String>) -> Self {
        self.peer_address = address;
        self
    }

    /// Record the `network.protocol.name` of the connection that opened it.
    #[must_use]
    pub fn with_network_protocol(mut self, name: Option<String>) -> Self {
        self.network_protocol = name;
        self
    }

    /// Who this session counts against for a per-owner quota: its
    /// [`owner`](Self::owner) principal, else its client address (keyed by
    /// `turbomcp_service`'s `client_key`: an IPv6 client by its `/64`), else
    /// nobody (a pipe carries one client).
    #[must_use]
    pub fn quota_key(&self) -> Option<String> {
        if let Some(owner) = &self.owner {
            return Some(format!("principal:{owner}"));
        }
        let address = self.peer_address.as_deref()?;
        Some(format!("ip:{}", turbomcp_service::spi::client_key(address)))
    }
}

/// A session a backend reclaimed for idling ([`SessionBackend::sweep_expired`]).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ExpiredSession {
    /// Its id.
    pub id: String,
    /// Its state as it expired, when the backend still has it.
    pub state: Option<Arc<SessionState>>,
}

impl ExpiredSession {
    /// Session `id` expired, with `state` if the backend kept it.
    #[must_use]
    pub fn new(id: impl Into<String>, state: Option<Arc<SessionState>>) -> Self {
        Self {
            id: id.into(),
            state,
        }
    }
}

/// A [`SessionBackend`] could not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The store is unreachable or failing. Temporary; the request is answered
    /// `503`, not as an unknown session, so clients don't all re-`initialize`
    /// at once against a store that is already down.
    #[error("session store unavailable: {0}")]
    Unavailable(String),
    /// The store is full and will not take another session right now.
    #[error("session store at capacity ({0} sessions)")]
    AtCapacity(usize),
    /// This caller already holds its quota of sessions
    /// ([`SessionStore::with_owner_quota`]); answered `429`.
    #[error("session quota reached ({0} sessions per client)")]
    QuotaExceeded(usize),
}

impl From<SessionError> for ProtocolError {
    fn from(e: SessionError) -> Self {
        match e {
            SessionError::QuotaExceeded(_) => ProtocolError::RateLimited(e.to_string()),
            _ => ProtocolError::Unavailable(e.to_string()),
        }
    }
}

type SessionMeta = (usize, Option<String>, ProtocolVersion);

/// The bundled in-memory session table: bounded, with an idle timeout.
///
/// Built on [`moka`]: reads are lock-free, and each read refreshes the
/// session's idle clock. A full table **refuses** a new session
/// ([`SessionError::AtCapacity`], `503`) rather than evicting a live one: with
/// least-recently-used eviction, anyone able to call `initialize` (which is
/// unauthenticated unless you add auth) could flood the table and push out
/// every real session. Idle sessions expire and make room on their own.
///
/// Sessions that expire are reported by [`sweep_expired`](Self::sweep_expired),
/// so the dispatcher can tear down their subscription routes, `GET` streams
/// and tasks.
///
/// No one caller may hold more than its quota of the table
/// ([`DEFAULT_OWNER_QUOTA`](Self::DEFAULT_OWNER_QUOTA), keyed by
/// [`SessionState::quota_key`]): without it, one anonymous peer could take
/// every slot and lock everyone else out until the sessions idled away.
pub struct SessionStore {
    cache: moka::sync::Cache<String, Arc<SessionState>>,
    capacity: usize,
    idle_timeout: Option<Duration>,
    owner_quota: Option<usize>,
    /// Live sessions per [`SessionState::quota_key`].
    owners: Arc<Mutex<HashMap<String, usize>>>,
    /// Non-refreshing read sidecar for `(owner, version)` so ownership and
    /// version probes (e.g. unauthorized `DELETE`) never extend a session's
    /// idle TTL.
    meta: Arc<Mutex<HashMap<String, SessionMeta>>>,
    expired: Arc<Mutex<VecDeque<ExpiredSession>>>,
    /// Exact live session count (moka's `entry_count` is eventually consistent).
    live: Arc<AtomicUsize>,
}

impl core::fmt::Debug for SessionStore {
    /// Counts, never ids: a session id is a bearer-equivalent handle that the
    /// transports spec requires be treated as a secret.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SessionStore")
            .field("capacity", &self.capacity)
            .field("idle_timeout", &self.idle_timeout)
            .field("owner_quota", &self.owner_quota)
            .field("live", &self.live.load(Ordering::Relaxed))
            .finish()
    }
}

impl SessionStore {
    /// Default maximum number of live sessions.
    pub const DEFAULT_CAPACITY: usize = 16_384;

    /// Default idle timeout: a session unused this long is gone, and its client
    /// re-`initialize`s.
    pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

    /// Default most sessions one caller (principal, else client address)
    /// may hold: a sixteenth of the default table.
    pub const DEFAULT_OWNER_QUOTA: usize = Self::DEFAULT_CAPACITY / 16;

    /// A store bounded to `capacity` sessions, with the
    /// [default idle timeout](Self::DEFAULT_IDLE_TIMEOUT) and
    /// [owner quota](Self::DEFAULT_OWNER_QUOTA).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self::build(
            capacity.max(1),
            Some(Self::DEFAULT_IDLE_TIMEOUT),
            Some(Self::DEFAULT_OWNER_QUOTA),
        )
    }

    /// Set the idle timeout: a session not used within `timeout` expires.
    /// `None` keeps sessions until they are deleted or the server restarts.
    #[must_use]
    pub fn with_idle_timeout(self, timeout: Option<Duration>) -> Self {
        Self::build(self.capacity, timeout, self.owner_quota)
    }

    /// Set the most sessions one caller may hold, keyed by
    /// [`SessionState::quota_key`]: the authenticated principal, else the
    /// client address. Raise it for a deployment where many clients share
    /// one address (a NAT, one service account); `None` lifts it.
    #[must_use]
    pub fn with_owner_quota(self, quota: Option<usize>) -> Self {
        Self::build(self.capacity, self.idle_timeout, quota.map(|q| q.max(1)))
    }

    fn build(capacity: usize, idle_timeout: Option<Duration>, owner_quota: Option<usize>) -> Self {
        let expired: Arc<Mutex<VecDeque<ExpiredSession>>> = Arc::default();
        let reported = Arc::clone(&expired);
        let expired_cap = capacity.max(1024);
        let owners: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let counted = Arc::clone(&owners);
        let meta: Arc<Mutex<HashMap<String, SessionMeta>>> = Arc::default();
        let meta_evict = Arc::clone(&meta);
        let live = Arc::new(AtomicUsize::new(0));
        let live_evict = Arc::clone(&live);
        let mut builder = moka::sync::Cache::builder()
            // A backstop: inserts are refused at capacity first, so this
            // only trims what concurrent `initialize`s squeeze past the check.
            .max_capacity(capacity as u64)
            .eviction_listener(move |id: Arc<String>, state: Arc<SessionState>, cause| {
                // A replaced session is the same session (a log level set);
                // anything else leaving the table frees its owner's slot.
                if cause != RemovalCause::Replaced {
                    live_evict.fetch_sub(1, Ordering::Relaxed);
                    {
                        let mut meta = meta_evict.lock();
                        if meta
                            .get(id.as_str())
                            .is_some_and(|(ptr, _, _)| *ptr == Arc::as_ptr(&state) as usize)
                        {
                            meta.remove(id.as_str());
                        }
                    }
                    if let Some(key) = state.quota_key() {
                        release(&mut counted.lock(), &key);
                    }
                }
                if matches!(cause, RemovalCause::Expired | RemovalCause::Size) {
                    let mut q = reported.lock();
                    if q.len() >= expired_cap {
                        q.pop_front();
                    }
                    q.push_back(ExpiredSession::new(id.as_ref().clone(), Some(state)));
                }
            });
        if let Some(timeout) = idle_timeout {
            builder = builder.time_to_idle(timeout);
        }
        Self {
            cache: builder.build(),
            capacity,
            idle_timeout,
            owner_quota,
            owners,
            meta,
            expired,
            live,
        }
    }

    /// Store (or replace) `state` under `id`.
    ///
    /// # Errors
    /// [`SessionError::AtCapacity`] when the table is full and `id` is new;
    /// [`SessionError::QuotaExceeded`] when `state`'s owner already holds its
    /// quota.
    pub fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
        let id_str = id.as_str().to_owned();
        let id_key = id_str.clone();
        // Settle lazy expiry/eviction counts before capacity checks.
        self.cache.run_pending_tasks();
        let mut state = Some(state);
        self.cache.entry(id_str).and_try_compute_with(
            |existing| -> Result<moka::ops::compute::Op<Arc<SessionState>>, SessionError> {
                let Some(next) = state.take() else {
                    return Ok(moka::ops::compute::Op::Nop);
                };
                if let Some(prev) = existing {
                    // Existing session replacement: keep owner quota consistent
                    // if the owner key changed (unexpected, but handled safely).
                    let old_key = prev.value().quota_key();
                    let new_key = next.quota_key();
                    if old_key != new_key {
                        let mut owners = self.owners.lock();
                        if let Some(ref k) = new_key {
                            let held = owners.entry(k.clone()).or_default();
                            if let Some(quota) = self.owner_quota.filter(|q| *held >= *q) {
                                return Err(SessionError::QuotaExceeded(quota));
                            }
                            *held += 1;
                        }
                        if let Some(ref k) = old_key {
                            release(&mut owners, k);
                        }
                    }
                    let arc = Arc::new(next);
                    self.meta.lock().insert(
                        id_key.clone(),
                        (
                            Arc::as_ptr(&arc) as usize,
                            arc.owner.clone(),
                            arc.version.clone(),
                        ),
                    );
                    return Ok(moka::ops::compute::Op::Put(arc));
                }
                if self
                    .live
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n < self.capacity).then_some(n + 1)
                    })
                    .is_err()
                {
                    return Err(SessionError::AtCapacity(self.capacity));
                }
                if let Some(key) = next.quota_key() {
                    let mut owners = self.owners.lock();
                    let held = owners.entry(key).or_default();
                    if let Some(quota) = self.owner_quota.filter(|quota| *held >= *quota) {
                        self.live.fetch_sub(1, Ordering::AcqRel);
                        return Err(SessionError::QuotaExceeded(quota));
                    }
                    *held += 1;
                }
                let arc = Arc::new(next);
                self.meta.lock().insert(
                    id_key.clone(),
                    (
                        Arc::as_ptr(&arc) as usize,
                        arc.owner.clone(),
                        arc.version.clone(),
                    ),
                );
                Ok(moka::ops::compute::Op::Put(arc))
            },
        )?;
        Ok(())
    }

    /// Look up a session, refreshing its idle clock. `None` means expired,
    /// deleted, or never created; the caller answers "unknown session".
    #[must_use]
    pub fn get(&self, id: &SessionId) -> Option<Arc<SessionState>> {
        self.cache.get(id.as_str())
    }

    /// Every session that has expired since the last call. The dispatcher
    /// calls this where sessions are minted and tears down each one's routes.
    ///
    /// # Panics
    /// If another thread panicked while recording an expiry.
    #[must_use]
    pub fn sweep_expired(&self) -> Vec<ExpiredSession> {
        self.cache.run_pending_tasks();
        self.expired.lock().drain(..).collect()
    }

    /// Whether `id` is a live session (does not refresh it).
    #[must_use]
    pub fn contains(&self, id: &SessionId) -> bool {
        self.cache.contains_key(id.as_str())
    }

    /// Read `(owner, version)` for a live session without refreshing its idle
    /// clock, so unauthorized `DELETE` or version probes cannot keep a session
    /// alive indefinitely.
    #[must_use]
    pub fn peek_owner_and_version(
        &self,
        id: &SessionId,
    ) -> Option<(Option<String>, ProtocolVersion)> {
        if !self.cache.contains_key(id.as_str()) {
            return None;
        }
        self.meta
            .lock()
            .get(id.as_str())
            .map(|(_, owner, version)| (owner.clone(), version.clone()))
    }

    /// Admit a request from `owner` on session `id` in a single mutex
    /// acquisition: verify ownership against the non-refreshing metadata
    /// sidecar first so a stranger's probe never extends the session's idle
    /// clock, then fetch (and refresh) the live session on match.
    #[must_use]
    pub fn admit(&self, id: &SessionId, owner: Option<&str>) -> Option<Arc<SessionState>> {
        let matches = {
            let meta = self.meta.lock();
            meta.get(id.as_str())
                .is_some_and(|(_, session_owner, _)| session_owner.as_deref() == owner)
        };
        if !matches {
            return None;
        }
        self.cache
            .get(id.as_str())
            .filter(|state| state.owner.as_deref() == owner)
    }

    /// Apply `change` to a session's state. Returns whether the session
    /// exists. `change` must not change [`owner`](SessionState::owner): the
    /// per-owner quota is counted by it.
    pub fn update(&self, id: &SessionId, change: impl Fn(&mut SessionState)) -> bool {
        let result = self
            .cache
            .entry_by_ref(id.as_str())
            .and_compute_with(|entry| {
                let Some(existing) = entry else {
                    // Never resurrect a session that was deleted or expired.
                    return moka::ops::compute::Op::Nop;
                };
                let mut next = SessionState::clone(existing.value());
                change(&mut next);
                let arc = Arc::new(next);
                self.meta.lock().insert(
                    id.as_str().to_owned(),
                    (
                        Arc::as_ptr(&arc) as usize,
                        arc.owner.clone(),
                        arc.version.clone(),
                    ),
                );
                moka::ops::compute::Op::Put(arc)
            });
        matches!(result, moka::ops::compute::CompResult::ReplacedWith(_))
    }

    /// Terminate a session, returning it if it existed.
    pub fn remove(&self, id: &SessionId) -> Option<Arc<SessionState>> {
        // Under the same per-key lock `update` takes: a plain removal racing
        // one could be undone by its write of the updated state.
        match self
            .cache
            .entry_by_ref(id.as_str())
            .and_compute_with(|entry| match entry {
                Some(_) => moka::ops::compute::Op::Remove,
                None => moka::ops::compute::Op::Nop,
            }) {
            moka::ops::compute::CompResult::Removed(entry) => Some(entry.into_value()),
            _ => None,
        }
    }

    /// Number of live sessions (settles pending maintenance first).
    #[must_use]
    pub fn len(&self) -> usize {
        self.cache.run_pending_tasks();
        usize::try_from(self.cache.entry_count()).unwrap_or(usize::MAX)
    }

    /// Whether no sessions are live.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Give back one of `key`'s sessions.
fn release(owners: &mut HashMap<String, usize>, key: &str) {
    if let Some(held) = owners.get_mut(key) {
        *held = held.saturating_sub(1);
        if *held == 0 {
            owners.remove(key);
        }
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }
}

/// Pluggable storage for legacy (`2025-06-18` / `2025-11-25`) session state.
///
/// The dispatcher only ever touches sessions through this trait, so the state
/// can live anywhere: the bundled [`SessionStore`] keeps it in process memory;
/// a shared backend keeps sessions across restarts and lets a replica that
/// receives a session's request (with sticky routing, see the module docs)
/// find it. Register one with `ServerBuilder::with_session_backend`.
///
/// Contract notes for implementors:
/// - [`get`](Self::get) refreshes the session's idle clock (it gates every
///   legacy request). `Ok(None)` means expired, deleted, or never created: the
///   client is answered "unknown session" and re-`initialize`s.
/// - `Err` means the store itself is failing, and is answered `503`, which
///   clients retry. Never report an outage as `Ok(None)`: that sends every
///   client to re-`initialize` at once.
/// - Eviction policy (capacity, TTL) belongs to the backend.
///   [`sweep_expired`](Self::sweep_expired) reports reclaimed ids so the
///   dispatcher can tear down their routes; a backend that expires internally
///   (e.g. Redis TTLs) may return only what it can enumerate, or nothing.
#[async_trait]
pub trait SessionBackend: Send + Sync {
    /// Store (or replace) `state` under `id`. Refusing a new session (at
    /// capacity) is an `Err`, which answers that `initialize` with `503`.
    async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError>;

    /// Look up a session, refreshing its idle clock.
    async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError>;

    /// Change a stored session: apply `change` to its current state and store
    /// the result. Returns whether the session exists. The dispatcher records
    /// a client's `logging/setLevel` choice this way; it never changes
    /// [`owner`](SessionState::owner), which a backend may index by.
    async fn update(
        &self,
        id: &SessionId,
        change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
    ) -> Result<bool, SessionError>;

    /// Terminate a session, returning its state if it existed (`Some` of a
    /// backend that can't read it back on removal is fine too, as long as it
    /// says the session existed).
    async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError>;

    /// Reclaim expired sessions (the dispatcher tears down each one's routes
    /// and reports how long it lived, when the state comes back with it).
    async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError>;

    /// The most sessions this backend holds, when it has a bound. The
    /// dispatcher keeps at most this many notification routes (`None`:
    /// [`SessionStore::DEFAULT_CAPACITY`]), and never evicts one to make room.
    fn capacity(&self) -> Option<usize> {
        None
    }

    /// Read a session's `(owner, version)` without refreshing its idle clock
    /// when the backend supports non-refreshing reads. Defaults to [`get`](Self::get).
    async fn peek_owner_and_version(
        &self,
        id: &SessionId,
    ) -> Result<Option<(Option<String>, ProtocolVersion)>, SessionError> {
        Ok(self
            .get(id)
            .await?
            .map(|state| (state.owner.clone(), state.version.clone())))
    }

    /// Admit a request from `owner` on session `id`: check ownership without
    /// refreshing on mismatch, and return the live [`SessionState`] (refreshing
    /// its idle clock) on match.
    ///
    /// Backends can override this to perform owner verification and idle-clock
    /// refresh in a single round trip. Defaults to [`peek_owner_and_version`](Self::peek_owner_and_version)
    /// followed by [`get`](Self::get).
    async fn admit(
        &self,
        id: &SessionId,
        owner: Option<&str>,
    ) -> Result<Option<Arc<SessionState>>, SessionError> {
        let Some((session_owner, _)) = self.peek_owner_and_version(id).await? else {
            return Ok(None);
        };
        if session_owner.as_deref() != owner {
            return Ok(None);
        }
        self.get(id).await
    }
}

#[async_trait]
impl SessionBackend for SessionStore {
    async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
        SessionStore::insert(self, id, state)
    }

    async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        Ok(SessionStore::get(self, id))
    }

    async fn update(
        &self,
        id: &SessionId,
        change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
    ) -> Result<bool, SessionError> {
        Ok(SessionStore::update(self, id, change))
    }

    async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        Ok(SessionStore::remove(self, id))
    }

    async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError> {
        Ok(SessionStore::sweep_expired(self))
    }

    fn capacity(&self) -> Option<usize> {
        Some(self.capacity)
    }

    async fn peek_owner_and_version(
        &self,
        id: &SessionId,
    ) -> Result<Option<(Option<String>, ProtocolVersion)>, SessionError> {
        Ok(SessionStore::peek_owner_and_version(self, id))
    }

    async fn admit(
        &self,
        id: &SessionId,
        owner: Option<&str>,
    ) -> Result<Option<Arc<SessionState>>, SessionError> {
        Ok(SessionStore::admit(self, id, owner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> SessionState {
        SessionState::new(
            ProtocolVersion::V2025_11_25,
            Implementation::new("test-client", "1.0"),
            serde_json::json!({}),
        )
    }

    #[test]
    fn insert_get_remove_round_trip() {
        let store = SessionStore::default();
        store.insert(&"a".into(), state()).unwrap();
        assert!(store.contains(&"a".into()));
        assert_eq!(
            store.get(&"a".into()).unwrap().client_info.name,
            "test-client"
        );
        assert!(store.remove(&"a".into()).is_some());
        assert!(store.get(&"a".into()).is_none());
        assert!(store.remove(&"a".into()).is_none());
    }

    /// A full table refuses a newcomer rather than evicting a live session:
    /// with LRU eviction, an `initialize` flood pushed out every real
    /// session.
    #[test]
    fn a_full_store_refuses_rather_than_evicts() {
        let store = SessionStore::with_capacity(2);
        store.insert(&"a".into(), state()).unwrap();
        store.insert(&"b".into(), state()).unwrap();
        assert_eq!(
            store.insert(&"c".into(), state()),
            Err(SessionError::AtCapacity(2))
        );
        assert!(store.contains(&"a".into()) && store.contains(&"b".into()));
        // Replacing an existing one is fine at capacity.
        store.insert(&"a".into(), state()).unwrap();
        // And a deletion makes room.
        assert!(store.remove(&"b".into()).is_some());
        store.insert(&"c".into(), state()).unwrap();
    }

    fn from(address: &str) -> SessionState {
        state().with_peer_address(Some(address.into()))
    }

    /// One caller can't take the table: a flood of `initialize`s from one
    /// address used to fill it and lock everyone else out for the idle hour.
    #[test]
    fn one_caller_holds_at_most_its_quota() {
        let store = SessionStore::with_capacity(16).with_owner_quota(Some(2));
        store.insert(&"a".into(), from("203.0.113.7")).unwrap();
        store.insert(&"b".into(), from("203.0.113.7")).unwrap();
        assert_eq!(
            store.insert(&"c".into(), from("203.0.113.7")),
            Err(SessionError::QuotaExceeded(2))
        );
        // Someone else is unaffected, and so is a pipe (no address).
        store.insert(&"d".into(), from("198.51.100.1")).unwrap();
        store.insert(&"e".into(), state()).unwrap();
        store.insert(&"f".into(), state()).unwrap();
        store.insert(&"g".into(), state()).unwrap();
        // Replacing one of its own sessions takes no new slot.
        store.insert(&"a".into(), from("203.0.113.7")).unwrap();
        // Ending one gives the slot back.
        assert!(store.remove(&"b".into()).is_some());
        store.insert(&"c".into(), from("203.0.113.7")).unwrap();
        // The quota survives a later builder step.
        let store = store.with_idle_timeout(None);
        store.insert(&"a".into(), from("203.0.113.7")).unwrap();
        store.insert(&"b".into(), from("203.0.113.7")).unwrap();
        assert!(store.insert(&"c".into(), from("203.0.113.7")).is_err());
    }

    #[test]
    fn a_principal_is_one_owner_wherever_it_connects_from() {
        let store = SessionStore::with_capacity(16).with_owner_quota(Some(1));
        let alice = |address: &str| from(address).with_owner(Some("iss|alice".into()));
        store.insert(&"a".into(), alice("203.0.113.7")).unwrap();
        assert!(store.insert(&"b".into(), alice("198.51.100.1")).is_err());
        // An anonymous caller on Alice's address is someone else.
        store.insert(&"c".into(), from("203.0.113.7")).unwrap();
    }

    #[test]
    fn an_ipv6_client_counts_by_its_64() {
        assert_eq!(
            from("2001:db8:1:2:aaaa::1").quota_key(),
            from("2001:db8:1:2:bbbb::9").quota_key()
        );
        assert_ne!(
            from("2001:db8:1:2::1").quota_key(),
            from("2001:db8:1:3::1").quota_key()
        );
        assert_eq!(
            from("::ffff:203.0.113.7").quota_key(),
            from("203.0.113.7").quota_key(),
            "a v4-mapped address is the v4 client"
        );
        assert_eq!(state().quota_key(), None);
    }

    #[test]
    fn a_quota_refusal_is_429_not_503() {
        assert!(matches!(
            ProtocolError::from(SessionError::QuotaExceeded(1)),
            ProtocolError::RateLimited(_)
        ));
        assert!(matches!(
            ProtocolError::from(SessionError::AtCapacity(1)),
            ProtocolError::Unavailable(_)
        ));
    }

    #[test]
    fn idle_sessions_expire_and_are_reported_once() {
        // Margins wide enough for a slow CI runner: the fresh session must
        // not expire before it is checked, the old ones must.
        let store =
            SessionStore::with_capacity(8).with_idle_timeout(Some(Duration::from_millis(500)));
        store.insert(&"a".into(), state()).unwrap();
        store.insert(&"b".into(), state()).unwrap();
        std::thread::sleep(Duration::from_millis(800));
        store.insert(&"c".into(), state()).unwrap();
        assert!(
            store.get(&"a".into()).is_none(),
            "idle past the timeout → gone"
        );
        let mut swept: Vec<String> = store
            .sweep_expired()
            .into_iter()
            .map(|expired| {
                assert!(expired.state.is_some(), "the state comes back with it");
                expired.id
            })
            .collect();
        swept.sort();
        assert_eq!(swept, vec!["a".to_owned(), "b".to_owned()]);
        assert!(store.contains(&"c".into()));
        assert!(store.sweep_expired().is_empty(), "reported once");
    }

    #[test]
    fn use_keeps_a_session_alive() {
        // Each gap is well inside the timeout, and together they are well
        // past it: only the reads can have kept it alive.
        let store = SessionStore::with_capacity(8).with_idle_timeout(Some(Duration::from_secs(1)));
        store.insert(&"a".into(), state()).unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(300));
            assert!(store.get(&"a".into()).is_some());
        }
    }

    #[test]
    fn no_idle_timeout_keeps_sessions() {
        let store = SessionStore::with_capacity(8).with_idle_timeout(None);
        store.insert(&"a".into(), state()).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(store.sweep_expired().is_empty());
        assert!(store.contains(&"a".into()));
    }

    #[test]
    fn update_changes_the_stored_state() {
        let store = SessionStore::default();
        store.insert(&"a".into(), state()).unwrap();
        let warn = |state: &mut SessionState| state.log_level = Some(LogLevel::Warning);
        assert!(store.update(&"a".into(), warn));
        assert_eq!(
            store.get(&"a".into()).unwrap().log_level,
            Some(LogLevel::Warning)
        );
        assert!(!store.update(&"missing".into(), warn));
    }

    /// A session ended while an `update` (a `logging/setLevel`) is applied
    /// to it stays ended: `update` never brings one back, and that holds
    /// only if the removal takes the same per-key lock the update does.
    #[test]
    fn a_session_removed_during_an_update_stays_removed() {
        let store = Arc::new(SessionStore::with_capacity(4));
        let warn = |state: &mut SessionState| state.log_level = Some(LogLevel::Warning);
        for round in 0..5_000 {
            let id: SessionId = format!("s{round}").as_str().into();
            store.insert(&id, state()).unwrap();
            let gate = Arc::new(std::sync::Barrier::new(2));
            let updater = {
                let (store, gate, id) = (Arc::clone(&store), Arc::clone(&gate), id.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    store.update(&id, warn);
                })
            };
            gate.wait();
            store.remove(&id);
            updater.join().unwrap();
            assert!(
                !store.contains(&id),
                "round {round}: the ended session came back"
            );
        }
    }

    /// An external backend stores the state as bytes and builds it back.
    #[test]
    fn session_state_round_trips_through_json() {
        let original = state()
            .with_owner(Some("https://issuer#alice".into()))
            .with_log_level(Some(LogLevel::Info));
        let bytes = serde_json::to_vec(&original).unwrap();
        let back: SessionState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn concurrent_inserts_at_capacity_never_evict_live_sessions() {
        let cap = 4;
        let store = Arc::new(SessionStore::with_capacity(cap));
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let store = Arc::clone(&store);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let id = SessionId::from(format!("s{i}").as_str());
                    store.insert(&id, state()).map(|()| id)
                })
            })
            .collect();
        let accepted: Vec<SessionId> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().ok())
            .collect();
        assert_eq!(accepted.len(), cap, "exactly capacity inserts should win");
        let _ = store.sweep_expired();
        for id in &accepted {
            assert!(
                store.contains(id),
                "accepted session {id:?} must not be evicted"
            );
            assert!(
                store.peek_owner_and_version(id).is_some(),
                "accepted session {id:?} must have peek metadata"
            );
        }
    }

    #[test]
    fn remove_then_reinsert_preserves_peek_metadata_across_maintenance() {
        let store = SessionStore::with_capacity(4);
        let id = SessionId::from("reused");
        let old = state().with_owner(Some("alice".into()));
        let new = state().with_owner(Some("bob".into()));

        store.insert(&id, old).unwrap();
        assert!(store.remove(&id).is_some());
        // Intentionally do NOT call sweep_expired/len before re-inserting,
        // and update so the eviction listener sees the replacement path too.
        store.insert(&id, new).unwrap();
        assert!(store.update(&id, |s| s.log_level = Some(LogLevel::Debug)));
        let _ = store.sweep_expired();
        assert_eq!(
            store.peek_owner_and_version(&id),
            Some((Some("bob".into()), ProtocolVersion::V2025_11_25))
        );
        // Removing again clears the metadata sidecar cleanly.
        assert!(store.remove(&id).is_some());
        let _ = store.sweep_expired();
        assert_eq!(store.peek_owner_and_version(&id), None);
    }

    #[test]
    fn admit_checks_owner_without_refreshing_idle_clock_on_mismatch() {
        let store =
            SessionStore::with_capacity(8).with_idle_timeout(Some(Duration::from_millis(600)));
        let id = SessionId::from("owned");
        store
            .insert(&id, state().with_owner(Some("iss|alice".into())))
            .unwrap();

        // Wrong owner is rejected without resetting the idle timer: probing
        // repeatedly across the idle window must still allow the session to expire.
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(200));
            assert!(store.admit(&id, Some("iss|mallory")).is_none());
            assert!(store.admit(&id, None).is_none());
        }
        assert!(
            store.admit(&id, Some("iss|alice")).is_none(),
            "failed owner probes must not keep an idle session alive"
        );

        // Matching owner succeeds and refreshes the idle timer.
        let id2 = SessionId::from("owned-live");
        store
            .insert(&id2, state().with_owner(Some("iss|alice".into())))
            .unwrap();
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(200));
            assert!(store.admit(&id2, Some("iss|alice")).is_some());
        }
    }
}
