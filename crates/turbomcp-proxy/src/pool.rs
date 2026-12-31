//! Which upstream connection serves a call: [`UpstreamKey`], and the pool
//! of connections it keys.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::Mutex;
use std::time::Duration;

use tokio::sync::OnceCell;
use turbomcp_core::{McpError, McpResult, RequestContext, SessionId};
use turbomcp_server::Subscriber;

use crate::link::{Lease, Link, Linker, Subject};

/// Which upstream connection serves a call.
///
/// The choice matters for an upstream that asks callers for input
/// (elicitation, sampling, roots) and for an upstream that keeps state per
/// connection. A request for input has to reach the caller whose call caused
/// it: on `2026-07-28` it comes back in the call's own result, so one
/// shared connection attributes every request. A `2025-*` upstream may send
/// one where nothing says whose it is (on stdio or WebSocket, or on a
/// Streamable HTTP upstream's standalone stream), and with two calls in
/// flight on one connection the proxy refuses it rather than guess. Keying
/// gives each caller (or session) its own connection, so the question is
/// never open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UpstreamKey {
    /// One connection for every caller: one upstream session, and the
    /// gateway's own identity there. Whatever the upstream authorizes or
    /// keeps per session is then the same for every caller; use
    /// [`Principal`](Self::Principal) (and token exchange, for the
    /// upstream to see each caller as themselves) where it must not be.
    Global,
    /// One connection per authenticated caller (issuer and subject);
    /// anonymous callers share one. Isolates per-user upstream state, and
    /// one child process per user for a stdio upstream.
    Principal,
    /// One connection per downstream session (`2025-*`). A `2026-07-28`
    /// request has no session and is keyed by its principal.
    Session,
}

/// Where a request's connection sits in the pool.
struct Slot {
    /// The pool key.
    key: String,
    /// The caller it counts against.
    caller: String,
    /// Downstream session ID when keyed by [`UpstreamKey::Session`].
    session_id: Option<String>,
    /// Every caller of its kind shares it (the [`Global`](UpstreamKey::Global)
    /// connection, or the one anonymous callers share), so it is never
    /// closed for idleness: there is no second one it would make room for,
    /// and closing it ends whatever the upstream keeps per connection (a
    /// browser session, a terminal) for everyone.
    shared: bool,
}

impl UpstreamKey {
    /// Where `base`'s connection sits in the pool.
    fn of(self, base: &RequestContext) -> Slot {
        self.slot(
            base.identity.principal_key(),
            base.extensions.get::<SessionId>(),
        )
    }

    /// The pool key of the connection that serves `subscriber`: the one
    /// whose upstream subscriptions are its watches, and whose updates only
    /// it (and whoever shares the key) may hear.
    pub(crate) fn key_for(self, subscriber: &Subscriber) -> String {
        self.slot(subscriber.principal.clone(), subscriber.session.as_ref())
            .key
    }

    /// Where the connection of a caller `principal`, on `session`, sits.
    fn slot(self, principal: Option<String>, session: Option<&SessionId>) -> Slot {
        let caller = principal
            .as_ref()
            .map_or_else(|| "anonymous".to_owned(), |p| format!("principal:{p}"));
        let (key, session_id, shared) = match (self, session) {
            (Self::Global, _) => (crate::remote::GLOBAL_KEY.to_owned(), None, true),
            (Self::Session, Some(s)) => (
                format!("session:{s}:{caller}"),
                Some(s.as_str().to_owned()),
                false,
            ),
            (Self::Principal | Self::Session, _) => (caller.clone(), None, principal.is_none()),
        };
        Slot {
            key,
            caller,
            session_id,
            shared,
        }
    }
}

/// How long an unused per-caller connection stays open, by default.
pub(crate) const DEFAULT_IDLE: Duration = Duration::from_secs(10 * 60);

/// How many keyed connections stay open at most, by default.
pub(crate) const DEFAULT_MAX: u64 = 1_000;

/// How many keyed connections one caller may hold at most, by default (one
/// per session, under [`UpstreamKey::Session`]).
pub(crate) const DEFAULT_MAX_PER_CALLER: u64 = 32;

/// Maximum interval between idle-connection sweeps.
const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// How long a key waits after its first failed dial before dialling again;
/// each further failure doubles it, up to [`BACKOFF_MAX`].
const BACKOFF_MIN: Duration = Duration::from_secs(1);

/// The longest a key waits between dials of an upstream that keeps failing.
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// How long to wait before trying again after `failures` failures in a row:
/// [`BACKOFF_MIN`] doubling to [`BACKOFF_MAX`], jittered (between half and
/// all of it), so what failed together doesn't all try again at the same
/// moment.
pub(crate) fn backoff(failures: u32) -> Duration {
    let full = BACKOFF_MIN
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(BACKOFF_MAX);
    let jitter = f64::from(getrandom::u32().unwrap_or(u32::MAX)) / f64::from(u32::MAX);
    full.mul_f64(0.5 + jitter / 2.0)
}

/// A key whose dials keep failing: calls are refused at once until `retry`,
/// when the next call dials again.
#[derive(Clone, Copy)]
struct Backoff {
    failures: u32,
    retry: std::time::Instant,
}

impl Backoff {
    /// The backoff after one more failure than `previous`.
    fn after(previous: Option<Self>) -> Self {
        let failures = previous.map_or(1, |b| b.failures.saturating_add(1));
        Self {
            failures,
            retry: std::time::Instant::now() + backoff(failures),
        }
    }
}

/// RAII admission permit: releases the slot synchronously on drop or explicit
/// [`Entry::release_permit`], without waiting for `moka`'s deferred eviction.
struct Permit {
    budget: Arc<Budget>,
    caller: String,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.budget.release(&self.caller);
    }
}

/// Secondary index mapping downstream session ID -> pool keys for O(1)
/// teardown in [`Pool::end_session`].
type SessionIndex = Arc<Mutex<HashMap<String, Vec<String>>>>;

/// One key's connection, and the caller it acts for.
struct Entry {
    permit: Mutex<Option<Permit>>,
    subject: Subject,
    link: OnceCell<Arc<Link>>,
    /// Downstream session ID when this entry belongs to [`UpstreamKey::Session`].
    session_id: Option<String>,
    /// Let go on purpose (its session ended): a dial still in flight for it
    /// does not bring it back.
    ended: AtomicBool,
    /// Ensures `retire(link)` is spawned at most once across eager removal and
    /// `moka`'s eviction listener.
    retired: AtomicBool,
    /// Ensures this entry's key is removed from the secondary session index at
    /// most once across eager removal and `moka`'s eviction listener.
    unindexed: AtomicBool,
    /// Calls waiting on the dial, the one dialling included: the entry is
    /// let go for a dial that never finished only when the last one leaves.
    waiting: AtomicUsize,
    /// Never closed for idleness (see [`Slot::shared`]).
    shared: bool,
}

impl Entry {
    fn new(
        permit: Permit,
        subject: Subject,
        link: OnceCell<Arc<Link>>,
        session_id: Option<String>,
        shared: bool,
    ) -> Self {
        Self {
            permit: Mutex::new(Some(permit)),
            subject,
            link,
            session_id,
            ended: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            unindexed: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            shared,
        }
    }

    fn release_permit(&self) {
        let _ = self.permit.lock().take();
    }

    /// Spawn [`retire`] for this entry's link at most once.
    fn retire_once(&self, runtime: &tokio::runtime::Handle) {
        if let Some(link) = self.link.get().cloned()
            && !self.retired.swap(true, Ordering::AcqRel)
        {
            runtime.spawn(retire(link));
        }
    }

    /// Remove one occurrence of `key` from `session_index`, at most once per
    /// entry so a late eviction listener cannot disturb a replacement entry
    /// under the same key.
    fn unindex_once(&self, key: &str, session_index: &SessionIndex) {
        if let Some(sid) = self.session_id.as_deref()
            && !self.unindexed.swap(true, Ordering::AcqRel)
        {
            let mut index = session_index.lock();
            if let Some(keys) = index.get_mut(sid) {
                if let Some(pos) = keys.iter().position(|k| k == key) {
                    keys.swap_remove(pos);
                }
                if keys.is_empty() {
                    index.remove(sid);
                }
            }
        }
    }

    /// Whether idleness may close it: not while it is shared, opening, in
    /// use, or subscribed to resources a downstream client watches.
    fn keeps_open(&self) -> bool {
        self.shared
            || self
                .link
                .get()
                .is_none_or(|link| link.in_use() || link.is_watching())
    }
}

type Cell = Arc<Entry>;

/// The connections held, in all and by caller: the admission budget.
#[derive(Default)]
struct Held {
    all: u64,
    by_caller: HashMap<String, u64>,
}

/// Admission to the pool. A full pool refuses a new key rather than evict
/// a live connection: with eviction, whoever opens sessions fastest (and
/// sessions are cheap) churns every other caller's upstream, and for a
/// stdio upstream spawns a process per key doing it.
struct Budget {
    max: u64,
    per_caller: u64,
    held: Mutex<Held>,
}

impl Budget {
    fn admit(self: &Arc<Self>, caller: &str, label: &str) -> McpResult<Permit> {
        let mut held = self.held.lock();
        if held.all >= self.max {
            return Err(McpError::transport(format!(
                "upstream {label} is at capacity ({} connections)",
                self.max
            )));
        }
        // Checked before anything is recorded, so a refused caller leaves
        // no entry behind.
        if held.by_caller.get(caller).copied().unwrap_or(0) >= self.per_caller {
            return Err(McpError::transport(format!(
                "this caller holds the most upstream {label} connections allowed ({})",
                self.per_caller
            )));
        }
        *held.by_caller.entry(caller.to_owned()).or_insert(0) += 1;
        held.all += 1;
        Ok(Permit {
            budget: Arc::clone(self),
            caller: caller.to_owned(),
        })
    }

    fn release(&self, caller: &str) {
        let mut held = self.held.lock();
        held.all = held.all.saturating_sub(1);
        if let Some(mine) = held.by_caller.get_mut(caller) {
            *mine -= 1;
            if *mine == 0 {
                held.by_caller.remove(caller);
            }
        }
    }
}

/// One call's wait on an entry's dial. The last call to leave a dial that
/// never finished (each gave up, or it failed) lets the entry go, freeing its
/// place in the budget; while another call still waits, the entry and the
/// dial are that call's.
struct DialGuard<'a> {
    pool: &'a Pool,
    key: &'a str,
    cell: &'a Cell,
}

impl<'a> DialGuard<'a> {
    fn join(pool: &'a Pool, key: &'a str, cell: &'a Cell) -> Self {
        cell.waiting.fetch_add(1, Ordering::AcqRel);
        Self { pool, key, cell }
    }
}

impl Drop for DialGuard<'_> {
    fn drop(&mut self) {
        let last = self.cell.waiting.fetch_sub(1, Ordering::AcqRel) == 1;
        if last && self.cell.link.get().is_none() {
            self.pool.remove(self.key, self.cell);
        }
    }
}

/// The connections to one upstream, by key.
pub(crate) struct Pool {
    key: UpstreamKey,
    linker: Linker,
    /// The connection made at startup to learn what the upstream serves,
    /// adopted by the first key that needs one.
    spare: Mutex<Option<Arc<Link>>>,
    links: moka::sync::Cache<String, Cell>,
    /// O(1) session ID -> pool keys secondary index for [`Self::end_session`].
    session_index: SessionIndex,
    runtime: tokio::runtime::Handle,
    budget: Arc<Budget>,
    /// Closes idle connections; `None` when nothing is closed for idleness.
    sweeper: Option<tokio::task::JoinHandle<()>>,
    shutting_down: AtomicBool,
    /// Every connection acts for its caller, whose token it needs.
    for_callers: bool,
    /// The keys whose last dial failed: an upstream that is down (a command
    /// that exits at startup, an endpoint in an outage) is dialled again
    /// after a growing wait, not once per request.
    backoff: moka::sync::Cache<String, Backoff>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(sweeper) = &self.sweeper {
            sweeper.abort();
        }
    }
}

impl Pool {
    pub(crate) fn new(
        key: UpstreamKey,
        linker: Linker,
        spare: Option<Arc<Link>>,
        (idle, max, per_caller): (Option<Duration>, u64, u64),
        for_callers: bool,
    ) -> Self {
        let runtime = tokio::runtime::Handle::current();
        let session_index: SessionIndex = Arc::default();
        let budget = Arc::new(Budget {
            max,
            per_caller,
            held: Mutex::default(),
        });
        // No capacity on the cache itself: admission is the budget's, and
        // the cache only ever drops a connection that went idle or died.
        let listener_runtime = runtime.clone();
        let listener_index = Arc::clone(&session_index);
        let mut links = moka::sync::Cache::builder().eviction_listener(
            move |key: Arc<String>, cell: Cell, _cause| {
                cell.release_permit();
                cell.unindex_once(&key, &listener_index);
                cell.retire_once(&listener_runtime);
            },
        );
        if let Some(idle) = idle {
            links = links.time_to_idle(idle);
        }
        let links: moka::sync::Cache<String, Cell> = links.build();
        let sweeper = idle.map(|idle| {
            let links = links.clone();
            let every = (idle / 3).clamp(Duration::from_millis(50), SWEEP_EVERY);
            tokio::spawn(async move {
                let mut every = tokio::time::interval(every);
                loop {
                    every.tick().await;
                    // Idleness is counted in lookups, not calls: a call
                    // outlasting the idle time would otherwise have its
                    // connection retired under it, and a slow dial its
                    // entry. A connection idleness may not close is touched
                    // instead.
                    for (key, cell) in &links {
                        if cell.keeps_open() {
                            let _ = links.get(&*key);
                        }
                    }
                    links.run_pending_tasks();
                }
            })
        });
        Self {
            key,
            linker,
            spare: Mutex::new(spare),
            links,
            session_index,
            runtime,
            budget,
            sweeper,
            shutting_down: AtomicBool::new(false),
            for_callers,
            backoff: moka::sync::Cache::builder()
                .max_capacity(max.saturating_mul(2))
                .time_to_live(BACKOFF_MAX.saturating_mul(2))
                .build(),
        }
    }

    /// The connection that serves `base`, opened (or reopened, if the last
    /// one died) as needed.
    pub(crate) async fn get(&self, base: &RequestContext) -> McpResult<Lease> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(McpError::transport(format!(
                "upstream {} is shutting down",
                self.linker.label
            )));
        }
        let Slot {
            key,
            caller,
            session_id,
            shared,
        } = self.key.of(base);
        let token = base.extensions.get::<turbomcp_service::SubjectToken>();
        if self.for_callers && token.is_none() {
            tracing::warn!(
                upstream = %self.linker.label,
                "no caller token to exchange: retain tokens on the gateway's authenticator"
            );
            return Err(McpError::internal(format!(
                "upstream {} acts for its caller, and the gateway kept no token to act with",
                self.linker.label
            )));
        }
        // A caller with no subject would share the one connection every such
        // caller shares, and that connection's exchanged identity is whichever
        // of them called last: one caller would reach the upstream as another.
        if self.for_callers && base.identity.principal_key().is_none() {
            tracing::warn!(
                upstream = %self.linker.label,
                "a caller with a token but no subject: the gateway's authenticator must name \
                 each caller for token exchange"
            );
            return Err(McpError::internal(format!(
                "upstream {} acts for its caller, and the gateway can't tell this caller apart \
                 from others",
                self.linker.label
            )));
        }
        if let Some(backoff) = self.backoff.get(&key) {
            let wait = backoff
                .retry
                .saturating_duration_since(std::time::Instant::now());
            if !wait.is_zero() {
                return Err(McpError::transport(format!(
                    "upstream {} unavailable (trying again in {}s)",
                    self.linker.label,
                    wait.as_secs().max(1)
                )));
            }
        }
        for _ in 0..2 {
            let cell = self
                .links
                .try_get_with(key.clone(), || {
                    let permit = self.budget.admit(&caller, &self.linker.label)?;
                    if let Some(sid) = session_id.as_deref() {
                        self.index_session_key(sid, &key);
                    }
                    Ok::<_, McpError>(Arc::new(Entry::new(
                        permit,
                        Subject::default(),
                        OnceCell::new(),
                        session_id.clone(),
                        shared,
                    )))
                })
                .map_err(|e| (*e).clone())?;
            if self.for_callers {
                *cell.subject.lock() = token.cloned();
            }
            let dialed = cell.link.get().is_none();
            let guard = DialGuard::join(self, &key, &cell);
            let link = cell
                .link
                .get_or_try_init(|| async {
                    let spare = self.spare.lock().take();
                    match spare {
                        Some(link) if link.is_alive() => {
                            // It watched nothing while it served no key; it
                            // now watches what this key's subscribers do.
                            if link.key().is_none() {
                                link.adopt(&key);
                                if let Some(resync) = self.linker.resync.get() {
                                    resync(Arc::clone(&link), false).await;
                                }
                            }
                            Ok(link)
                        }
                        _ => {
                            let subject = self.for_callers.then(|| Arc::clone(&cell.subject));
                            let dialed = self.linker.link(subject, Some(key.clone())).await;
                            match &dialed {
                                Ok(_) => self.backoff.invalidate(&key),
                                Err(_) => {
                                    let previous = self.backoff.get(&key);
                                    self.backoff.insert(key.clone(), Backoff::after(previous));
                                }
                            }
                            dialed
                        }
                    }
                })
                .await
                .map_err(|e| {
                    tracing::warn!(
                        upstream = %self.linker.label,
                        error = %crate::error::chain(&e),
                        "upstream unavailable"
                    );
                    // A key that never connected holds no place in the pool,
                    // once no other call is waiting to dial it again (the
                    // guard's drop decides).
                    McpError::transport(format!("upstream {} unavailable", self.linker.label))
                })
                .map(Arc::clone)?;
            drop(guard);
            if self.shutting_down.load(Ordering::Acquire) {
                self.remove(&key, &cell);
                link.shutdown().await;
                return Err(McpError::transport(format!(
                    "upstream {} is shutting down",
                    self.linker.label
                )));
            }
            let cell = if dialed {
                match self.keep(&key, &cell, &link, &caller) {
                    Ok(Some(kept)) => kept,
                    // Another call waiting on the same dial may hold this
                    // connection already: it ends once no call uses it.
                    Ok(None) => {
                        // Another connection serves the key now: use that.
                        tokio::spawn(retire(link));
                        continue;
                    }
                    Err(refused) => {
                        tokio::spawn(retire(link));
                        return Err(refused);
                    }
                }
            } else {
                cell
            };
            if link.is_alive() {
                return Ok(Lease::new(link));
            }
            // It died (the child exited, the stream closed for good): open
            // another, once.
            self.remove(&key, &cell);
        }
        Err(McpError::transport(format!(
            "upstream {} closed the connection",
            self.linker.label
        )))
    }

    /// The entry that holds `link`, which this call has just seen `cell`'s
    /// dial open. While it was opening, the entry may have left the pool:
    /// the call that started the dial gave up or failed, this one took it
    /// over, and a connection the pool doesn't hold is never counted against
    /// the budget, retired once idle, or ended at shutdown. So where the key
    /// is free the connection goes back in, admitted afresh, in a new entry
    /// (one the pool let go keeps no permit). `None`: another connection
    /// took the key meanwhile.
    fn keep(
        &self,
        key: &str,
        cell: &Cell,
        link: &Arc<Link>,
        caller: &str,
    ) -> McpResult<Option<Cell>> {
        let mut kept = Ok(None);
        self.links
            .entry(key.to_owned())
            .and_compute_with(|entry| match entry {
                Some(entry) => {
                    if entry
                        .value()
                        .link
                        .get()
                        .is_some_and(|l| Arc::ptr_eq(l, link))
                    {
                        kept = Ok(Some(entry.into_value()));
                    }
                    moka::ops::compute::Op::Nop
                }
                None if cell.ended.load(Ordering::Acquire) => {
                    kept = Err(McpError::transport(format!(
                        "upstream {}: the session ended",
                        self.linker.label
                    )));
                    moka::ops::compute::Op::Nop
                }
                None => match self.budget.admit(caller, &self.linker.label) {
                    Ok(permit) => {
                        if let Some(sid) = cell.session_id.as_deref() {
                            self.index_session_key(sid, key);
                        }
                        let entry = Arc::new(Entry::new(
                            permit,
                            Arc::clone(&cell.subject),
                            OnceCell::new_with(Some(Arc::clone(link))),
                            cell.session_id.clone(),
                            cell.shared,
                        ));
                        kept = Ok(Some(Arc::clone(&entry)));
                        moka::ops::compute::Op::Put(entry)
                    }
                    Err(refused) => {
                        kept = Err(refused);
                        moka::ops::compute::Op::Nop
                    }
                },
            });
        kept
    }

    /// Record `key` under `session_id` in the secondary session index.
    fn index_session_key(&self, session_id: &str, key: &str) {
        self.session_index
            .lock()
            .entry(session_id.to_owned())
            .or_default()
            .push(key.to_owned());
    }

    /// Drop `key`'s entry if it is still `cell`: another call may already
    /// have replaced it. Releases its budget permit synchronously so a
    /// replacement can be admitted immediately even at capacity, and retires
    /// its link immediately (at most once) so disabling the idle sweeper
    /// never leaks ended connections or stdio child processes.
    fn remove(&self, key: &str, cell: &Cell) {
        let mut removed = false;
        self.links
            .entry(key.to_owned())
            .and_compute_with(|entry| match entry {
                Some(entry) if Arc::ptr_eq(entry.value(), cell) => {
                    removed = true;
                    moka::ops::compute::Op::Remove
                }
                _ => moka::ops::compute::Op::Nop,
            });
        if removed {
            cell.release_permit();
            cell.unindex_once(key, &self.session_index);
            cell.retire_once(&self.runtime);
            self.links.run_pending_tasks();
        }
    }

    /// Every open connection, the spare included.
    pub(crate) fn live_links(&self) -> Vec<Arc<Link>> {
        self.links
            .iter()
            .filter_map(|(_, cell)| cell.link.get().cloned())
            .chain(self.spare.lock().clone())
            .filter(|link| link.is_alive())
            .collect()
    }

    /// End the connection(s) of session `id`, if it has any, in O(1) via the
    /// secondary session index.
    pub(crate) fn end_session(&self, id: &str) {
        if self.key == UpstreamKey::Session {
            let keys = self.session_index.lock().remove(id).unwrap_or_default();
            for key in keys {
                if let Some(cell) = self.links.get(&key) {
                    cell.ended.store(true, Ordering::Release);
                    self.remove(&key, &cell);
                }
            }
        }
    }

    /// End every connection.
    pub(crate) async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(sweeper) = &self.sweeper {
            sweeper.abort();
        }
        let mut links: Vec<Arc<Link>> = Vec::new();
        for (_, cell) in &self.links {
            cell.retired.store(true, Ordering::Release);
            if let Some(link) = cell.link.get().cloned() {
                links.push(link);
            }
        }
        if let Some(spare) = self.spare.lock().take() {
            links.push(spare);
        }
        futures::future::join_all(links.iter().map(|link| link.shutdown())).await;
        self.session_index.lock().clear();
        self.links.invalidate_all();
        self.links.run_pending_tasks();
    }
}

/// How long an evicted connection waits for the calls using it.
const RETIRE_AFTER_AT_MOST: Duration = Duration::from_secs(5 * 60);

/// End an evicted connection once no call is still using it.
async fn retire(link: Arc<Link>) {
    link.released(RETIRE_AFTER_AT_MOST).await;
    link.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each failure doubles the wait, from a second up to a minute, and the
    /// jitter only ever shortens it, by at most half.
    #[test]
    fn a_failing_dial_backs_off() {
        let mut last = None;
        for failures in 1..=10u32 {
            let before = std::time::Instant::now();
            let backoff = Backoff::after(last);
            assert_eq!(backoff.failures, failures);
            let wait = backoff.retry - before;
            let full = (BACKOFF_MIN * 2u32.pow(failures - 1)).min(BACKOFF_MAX);
            assert!(
                wait >= full / 2 && wait <= full + Duration::from_millis(50),
                "{wait:?}"
            );
            last = Some(backoff);
        }
    }

    #[test]
    fn a_full_pool_refuses_rather_than_evicts() {
        let budget = Arc::new(Budget {
            max: 3,
            per_caller: 2,
            held: Mutex::default(),
        });
        let p_ada1 = budget.admit("ada", "up").unwrap();
        let _p_ada2 = budget.admit("ada", "up").unwrap();
        let mine = budget.admit("ada", "up").err().unwrap();
        assert!(mine.to_string().contains("most upstream"), "{mine}");
        assert!(mine.is_retryable());
        let p_bob = budget.admit("bob", "up").unwrap();
        let full = budget.admit("cy", "up").err().unwrap();
        assert!(full.to_string().contains("at capacity"), "{full}");

        drop(p_ada1);
        let _p_cy = budget.admit("cy", "up").unwrap();
        drop(p_bob);
        assert!(!budget.held.lock().by_caller.contains_key("bob"));
    }
}
