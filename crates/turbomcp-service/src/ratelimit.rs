//! The HTTP rate-limiting seam.
//!
//! Like [auth](crate::HttpAuthenticator), rate limiting is **HTTP-transport-level**
//! in this design: the `429 Too Many Requests` + `Retry-After` response and the
//! per-source-IP fallback key both live at the HTTP boundary, and stdio (a
//! single trusted local connection) is never limited. So the transport holds a
//! limiter behind `Arc<dyn RateLimiter>` and charges one request against a
//! [`RateKey`] before dispatch.
//!
//! The key is identity-derived: an authenticated request is charged per
//! authenticated subject (so one principal can't exhaust another's budget),
//! and an anonymous request per source IP. The shipped [`GovernorRateLimiter`]
//! is an in-process [GCRA](https://en.wikipedia.org/wiki/Generic_cell_rate_algorithm)
//! limiter ([`governor`]); the trait is the seam a distributed (e.g. Redis)
//! limiter would implement for multi-instance deployments.

use std::future::Future;
use std::net::IpAddr;
#[cfg(feature = "governor")]
use std::num::NonZeroU32;
use std::pin::Pin;
#[cfg(feature = "governor")]
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(feature = "governor")]
use governor::Quota;
#[cfg(feature = "governor")]
use governor::clock::{Clock, DefaultClock};

/// The bucket a request is charged against.
///
/// Authenticated requests key on the subject; anonymous requests key on the
/// source IP; [`RateKey::Global`] is the fallback when neither is available
/// (e.g. a test harness with no peer address) — a single shared bucket.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
#[non_exhaustive]
pub enum RateKey {
    /// Per authenticated subject (an `Identity::Bearer` or `Custom` subject).
    Subject(String),
    /// Per source IP (anonymous requests). Build it with
    /// [`client`](Self::client), which counts an IPv6 client by its `/64`.
    Ip(IpAddr),
    /// One shared bucket — used when no subject and no peer address is known.
    Global,
}

impl RateKey {
    /// The bucket for an anonymous client at `ip`: an IPv4-mapped address as
    /// its IPv4 address, and any other IPv6 client by its `/64`, so one
    /// holding a block of addresses can't rotate through them for a fresh
    /// budget each time.
    #[must_use]
    pub fn client(ip: IpAddr) -> Self {
        Self::Ip(crate::network::client_ip(ip))
    }
}

/// The future an [`AsyncRateLimiter`] answers with (boxed, so the trait
/// stays dyn-compatible for `Arc<dyn AsyncRateLimiter>`, as
/// [`AuthFuture`](crate::AuthFuture) does for authenticators).
pub type RateLimitFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Duration>> + Send + 'a>>;

/// A pluggable rate limiter (HTTP transport-level; mirrors
/// [`HttpAuthenticator`](crate::HttpAuthenticator)), answered in place: the
/// in-process kind, such as [`GovernorRateLimiter`]. A limiter that has to
/// ask something else, a shared store for several instances say, implements
/// [`AsyncRateLimiter`] instead. Every `RateLimiter` is an `AsyncRateLimiter`.
pub trait RateLimiter: Send + Sync {
    /// Charge one request against `key`. `Ok(())` admits it; `Err(retry_after)`
    /// rejects it, carrying the soonest a retry could succeed — the HTTP
    /// transport renders that as `429` + `Retry-After`.
    ///
    /// # Errors
    /// The soonest a retry could succeed, when the request is over budget.
    fn check(&self, key: &RateKey) -> Result<(), Duration>;
}

/// A rate limiter that answers asynchronously: one backed by a store shared
/// between instances (Redis, Memcached, an Envoy rate-limit service), which
/// must not block a runtime worker while it asks. The HTTP transport charges
/// every request through this trait; a [`RateLimiter`] is one already.
pub trait AsyncRateLimiter: Send + Sync {
    /// Charge one request against `key`, as [`RateLimiter::check`] does.
    ///
    /// # Errors
    /// The soonest a retry could succeed, when the request is over budget.
    fn charge<'a>(&'a self, key: &'a RateKey) -> RateLimitFuture<'a>;
}

impl<L: RateLimiter + ?Sized> AsyncRateLimiter for L {
    fn charge<'a>(&'a self, key: &'a RateKey) -> RateLimitFuture<'a> {
        Box::pin(std::future::ready(self.check(key)))
    }
}

impl<L: AsyncRateLimiter + ?Sized> AsyncRateLimiter for std::sync::Arc<L> {
    fn charge<'a>(&'a self, key: &'a RateKey) -> RateLimitFuture<'a> {
        (**self).charge(key)
    }
}

/// How often (in checks) [`GovernorRateLimiter`] reclaims the keys whose
/// buckets have refilled (idle clients): `governor` never evicts on its own.
#[cfg(feature = "governor")]
const SHRINK_EVERY: usize = 1024;

/// While the table is full, the soonest [`GovernorRateLimiter`] reclaims
/// again. Reclaiming walks the whole table, so a full one must not do it on
/// every request.
#[cfg(feature = "governor")]
const RECLAIM_WHEN_FULL_EVERY: Duration = Duration::from_secs(1);

/// The most keys [`GovernorRateLimiter`] holds a bucket for, by default.
#[cfg(feature = "governor")]
const DEFAULT_MAX_KEYS: usize = 65_536;

#[cfg(feature = "governor")]
mod bounded {
    use std::collections::HashMap;
    use std::hash::{BuildHasher as _, RandomState};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use governor::clock::{Clock as _, DefaultClock, Reference as _};
    use governor::nanos::Nanos;
    use governor::state::keyed::ShrinkableKeyedStateStore;
    use governor::state::{InMemoryState, NotKeyed, StateStore};
    use parking_lot::Mutex;

    use super::RateKey;

    /// One key's bucket: `governor`'s GCRA state, and when that state next
    /// refills completely (which `governor` keeps to itself), so an idle
    /// bucket can be told from a busy one.
    #[derive(Default)]
    pub(super) struct Bucket {
        state: InMemoryState,
        full_at: AtomicU64,
    }

    impl Bucket {
        fn measure<T, E>(
            &self,
            f: impl Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
        ) -> Result<T, E> {
            self.state.measure_and_replace(&NotKeyed::NonKey, |prev| {
                let (out, next) = f(prev)?;
                self.full_at.fetch_max(next.as_u64(), Ordering::Relaxed);
                Ok((out, next))
            })
        }

        fn full_at(&self) -> u64 {
            self.full_at.load(Ordering::Relaxed)
        }
    }

    const SHARDS: usize = 16;

    /// One shard of the table: the buckets it holds, and the overflow bucket
    /// a key it can't hold is charged to.
    struct Shard {
        table: Mutex<Table>,
        overflow: Bucket,
        cap: usize,
    }

    struct Table {
        buckets: HashMap<RateKey, Bucket>,
        /// No bucket here has a smaller `full_at` (see
        /// [`BoundedStore::idle_below`]), so a full shard with nothing idle is
        /// not scanned again on every newcomer. Each scan sets it to the
        /// smallest it saw, each new bucket lowers it to its own, and a held
        /// bucket's `full_at` only grows, so it stays a lower bound.
        idle_from: u64,
    }

    /// Sharded keyed state behind [`GovernorRateLimiter`](super::GovernorRateLimiter):
    /// at most `max_keys` keys hold a bucket, spread over 16 shards so checks
    /// don't contend on one lock. A key a full shard doesn't hold takes the
    /// place of an idle bucket (one that has refilled completely, so its
    /// client loses nothing), and with none idle is charged to the shard's
    /// overflow bucket, shared by every such key, until one is. A bucket that
    /// isn't idle is never dropped: a client can't reset its own budget by
    /// cycling through more keys than the table holds.
    pub(super) struct BoundedStore {
        shards: Vec<Shard>,
        /// Seeded once per store, so which shard a key lands in can't be
        /// worked out from outside and one shard flooded on purpose.
        hasher: RandomState,
        len: AtomicUsize,
        /// The store's own reading of `governor`'s clock: a bucket is idle
        /// once `full_at <= now - interval`, the rule `governor` reclaims by.
        clock: DefaultClock,
        start: <DefaultClock as governor::clock::Clock>::Instant,
        interval: Nanos,
    }

    impl BoundedStore {
        pub(super) fn new(max_keys: usize, quota: governor::Quota, clock: &DefaultClock) -> Self {
            let max_keys = max_keys.max(1);
            let count = max_keys.min(SHARDS);
            let base = max_keys / count;
            let extra = max_keys % count;
            let shards = (0..count)
                .map(|i| Shard {
                    table: Mutex::new(Table {
                        buckets: HashMap::new(),
                        idle_from: 0,
                    }),
                    overflow: Bucket::default(),
                    cap: (base + usize::from(i < extra)).max(1),
                })
                .collect();
            Self {
                shards,
                hasher: RandomState::new(),
                len: AtomicUsize::new(0),
                clock: clock.clone(),
                start: clock.now(),
                interval: Nanos::from(quota.replenish_interval()),
            }
        }

        fn shard_for(&self, key: &RateKey) -> &Shard {
            let idx = (self.hasher.hash_one(key) as usize) % self.shards.len();
            &self.shards[idx]
        }

        /// A bucket whose `full_at` is at most this has refilled completely,
        /// by the rule `governor`'s own reclaim drops buckets by. Read from a
        /// clock started just before `governor`'s, so it runs a hair ahead;
        /// the `interval` it trails by is far longer than that.
        fn idle_below(&self) -> u64 {
            self.clock
                .now()
                .duration_since(self.start)
                .saturating_sub(self.interval)
                .as_u64()
        }
    }

    impl StateStore for BoundedStore {
        type Key = RateKey;

        fn measure_and_replace<T, F, E>(&self, key: &RateKey, f: F) -> Result<T, E>
        where
            F: Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
        {
            let shard = self.shard_for(key);
            let mut table = shard.table.lock();
            if let Some(bucket) = table.buckets.get(key) {
                return bucket.measure(f);
            }
            if table.buckets.len() >= shard.cap {
                let idle_below = self.idle_below();
                if table.idle_from > idle_below {
                    drop(table);
                    return shard.overflow.measure(f);
                }
                // One pass: the most idle bucket, and the soonest any other
                // could be idle.
                let mut oldest: Option<(&RateKey, u64)> = None;
                let mut next = u64::MAX;
                for (k, bucket) in &table.buckets {
                    let full_at = bucket.full_at();
                    match oldest {
                        Some((_, o)) if full_at >= o => next = next.min(full_at),
                        _ => {
                            if let Some((_, o)) = oldest {
                                next = next.min(o);
                            }
                            oldest = Some((k, full_at));
                        }
                    }
                }
                match oldest {
                    Some((victim, full_at)) if full_at <= idle_below => {
                        let victim = victim.clone();
                        table.buckets.remove(&victim);
                        table.idle_from = next;
                    }
                    _ => {
                        table.idle_from = oldest.map_or(u64::MAX, |(_, o)| o);
                        drop(table);
                        return shard.overflow.measure(f);
                    }
                }
            } else {
                self.len.fetch_add(1, Ordering::Relaxed);
            }
            let bucket = table.buckets.entry(key.clone()).or_default();
            let out = bucket.measure(f);
            let full_at = bucket.full_at();
            table.idle_from = table.idle_from.min(full_at);
            out
        }
    }

    impl ShrinkableKeyedStateStore<RateKey> for BoundedStore {
        fn retain_recent(&self, drop_below: Nanos) {
            let drop_below = drop_below.as_u64();
            for shard in &self.shards {
                let mut table = shard.table.lock();
                let before = table.buckets.len();
                table
                    .buckets
                    .retain(|_, bucket| bucket.full_at() > drop_below);
                self.len
                    .fetch_sub(before - table.buckets.len(), Ordering::Relaxed);
            }
        }

        fn shrink_to_fit(&self) {
            for shard in &self.shards {
                shard.table.lock().buckets.shrink_to_fit();
            }
        }

        fn len(&self) -> usize {
            self.len.load(Ordering::Relaxed)
        }

        fn is_empty(&self) -> bool {
            self.len() == 0
        }
    }
}

/// An in-process [GCRA](governor) rate limiter, keyed by [`RateKey`].
///
/// Each key gets an independent token bucket; the constructor sets the
/// steady-state rate and the burst allowance. Memory is bounded: at most
/// [`with_max_keys`](Self::with_max_keys) keys hold a bucket (65,536 by
/// default), and buckets that have refilled (idle clients) are reclaimed
/// every 1,024 checks, and at most once a second while the table is full.
/// The table is split into 16 shards. A key a full shard doesn't hold takes
/// the place of a bucket that has refilled, and with none is charged to that
/// shard's overflow bucket, shared with every other such key. The keys the
/// table holds keep their own buckets until those refill, so a client can't
/// win a fresh burst by cycling through more keys than the table holds.
#[cfg(feature = "governor")]
#[cfg_attr(docsrs, doc(cfg(feature = "governor")))]
pub struct GovernorRateLimiter {
    inner: governor::RateLimiter<RateKey, bounded::BoundedStore, DefaultClock>,
    quota: Quota,
    clock: DefaultClock,
    checks: AtomicUsize,
    max_keys: usize,
    started: std::time::Instant,
    /// When the last reclaim of a full table ran, in milliseconds since
    /// `started`.
    reclaimed_at: AtomicU64,
}

#[cfg(feature = "governor")]
impl core::fmt::Debug for GovernorRateLimiter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GovernorRateLimiter")
            .field("tracked_keys", &self.inner.len())
            .field("max_keys", &self.max_keys)
            .field("checks", &self.checks.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "governor")]
impl GovernorRateLimiter {
    fn from_quota(quota: Quota) -> Self {
        let clock = DefaultClock::default();
        Self {
            inner: governor::RateLimiter::new(
                quota,
                bounded::BoundedStore::new(DEFAULT_MAX_KEYS, quota, &clock),
                clock.clone(),
            ),
            quota,
            clock,
            checks: AtomicUsize::new(0),
            max_keys: DEFAULT_MAX_KEYS,
            started: std::time::Instant::now(),
            reclaimed_at: AtomicU64::new(0),
        }
    }

    /// Hold a bucket for at most `max_keys` keys (at least one). While the
    /// table is full, a key it doesn't hold takes the place of a bucket that
    /// has refilled, or else is charged to an overflow bucket shared by every
    /// such key in its shard. A flood of fresh subjects or addresses costs
    /// memory up to this bound and no further, at most 16 overflow budgets in
    /// rate, and the clients already in the table keep their own budgets.
    #[must_use]
    pub fn with_max_keys(mut self, max_keys: usize) -> Self {
        self.max_keys = max_keys.max(1);
        self.inner = governor::RateLimiter::new(
            self.quota,
            bounded::BoundedStore::new(self.max_keys, self.quota, &self.clock),
            self.clock.clone(),
        );
        self
    }

    /// A limiter allowing `rate` requests per second per key, with a burst
    /// allowance equal to `rate` (the `governor` default for `per_second`).
    #[must_use]
    pub fn per_second(rate: NonZeroU32) -> Self {
        Self::from_quota(Quota::per_second(rate))
    }

    /// A limiter allowing `rate` requests per second per key with a distinct
    /// `burst` ceiling (the maximum a key may spend in one instant).
    #[must_use]
    pub fn per_second_burst(rate: NonZeroU32, burst: NonZeroU32) -> Self {
        Self::from_quota(Quota::per_second(rate).allow_burst(burst))
    }

    /// A limiter that gives each key one request back every `period`, up to
    /// `burst` at once: rates slower than one a second (`period` of a
    /// minute is one a minute). `None` for a zero `period`.
    #[must_use]
    pub fn per_period(period: Duration, burst: NonZeroU32) -> Option<Self> {
        Quota::with_period(period).map(|quota| Self::from_quota(quota.allow_burst(burst)))
    }

    /// Whether a full table may be reclaimed now: at most once every
    /// [`RECLAIM_WHEN_FULL_EVERY`], by one caller.
    fn reclaim_when_full(&self) -> bool {
        if self.inner.len() < self.max_keys {
            return false;
        }
        let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last = self.reclaimed_at.load(Ordering::Relaxed);
        let every = u64::try_from(RECLAIM_WHEN_FULL_EVERY.as_millis()).unwrap_or(u64::MAX);
        now.saturating_sub(last) >= every
            && self
                .reclaimed_at
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }
}

#[cfg(feature = "governor")]
impl RateLimiter for GovernorRateLimiter {
    fn check(&self, key: &RateKey) -> Result<(), Duration> {
        if self
            .checks
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(SHRINK_EVERY)
            || self.reclaim_when_full()
        {
            self.inner.retain_recent();
            self.inner.shrink_to_fit();
        }
        self.inner
            .check_key(key)
            .map_err(|not_until| not_until.wait_time_from(self.clock.now()))
    }
}

#[cfg(all(test, feature = "governor"))]
mod tests {
    use super::*;

    fn nz(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    fn subject(name: &str) -> RateKey {
        RateKey::Subject(name.into())
    }

    #[test]
    fn admits_within_budget_then_rejects() {
        // burst of 2: two immediate checks pass, the third is over budget.
        let limiter = GovernorRateLimiter::per_second_burst(nz(1), nz(2));
        let key = RateKey::Ip("127.0.0.1".parse().unwrap());
        assert!(limiter.check(&key).is_ok());
        assert!(limiter.check(&key).is_ok());
        let retry = limiter.check(&key).expect_err("third over budget");
        assert!(retry > Duration::ZERO);
    }

    #[test]
    fn keys_have_independent_buckets() {
        let limiter = GovernorRateLimiter::per_second_burst(nz(1), nz(1));
        let (a, b) = (subject("alice"), subject("bob"));
        assert!(limiter.check(&a).is_ok());
        // alice is now exhausted, but bob has his own bucket.
        assert!(limiter.check(&a).is_err());
        assert!(limiter.check(&b).is_ok());
    }

    /// A key the full table holds stays exhausted however many new keys
    /// arrive, and the newcomers share one overflow budget. Evicting the
    /// least idle bucket instead handed the held key a fresh burst as soon as
    /// it came back, so cycling through more keys than the table holds
    /// lifted the limit altogether.
    #[test]
    fn a_held_key_stays_exhausted_through_a_flood_of_new_keys() {
        // Nothing refills for an hour.
        let limiter = GovernorRateLimiter::per_period(Duration::from_secs(3600), nz(2))
            .unwrap()
            .with_max_keys(1);
        let held = subject("held");
        assert!(limiter.check(&held).is_ok());
        assert!(limiter.check(&held).is_ok());
        assert!(limiter.check(&held).is_err(), "held has spent its burst");

        let admitted = (0..1000u32)
            .filter(|i| limiter.check(&subject(&i.to_string())).is_ok())
            .count();
        assert_eq!(admitted, 2, "the flood shares one overflow burst");
        assert!(
            limiter.check(&held).is_err(),
            "held kept its exhausted bucket"
        );
        assert_eq!(limiter.inner.len(), 1);
    }

    /// A bucket that has refilled makes room for a newcomer, which gets its
    /// own bucket rather than the shared overflow one.
    #[test]
    fn an_idle_bucket_makes_room_for_a_new_key() {
        // Slow enough that the checks after the sleep all fall inside one
        // period, even on a loaded machine.
        let limiter = GovernorRateLimiter::per_period(Duration::from_millis(250), nz(1))
            .unwrap()
            .with_max_keys(1);
        assert!(limiter.check(&subject("gone")).is_ok());
        std::thread::sleep(Duration::from_millis(600));
        assert!(limiter.check(&subject("new")).is_ok(), "takes gone's place");
        assert_eq!(limiter.inner.len(), 1);
        // `new` holds a busy bucket now, so the next newcomer is charged to
        // the overflow bucket, which nobody has spent.
        assert!(limiter.check(&subject("next")).is_ok());
        assert!(limiter.check(&subject("after")).is_err());
    }

    /// A flood of fresh keys on a slow quota (nothing refills for an hour)
    /// costs memory up to the ceiling and no further.
    #[test]
    fn the_table_never_holds_more_than_its_ceiling() {
        let limiter = GovernorRateLimiter::per_period(Duration::from_secs(3600), nz(1))
            .unwrap()
            .with_max_keys(8);
        for i in 0..1000u32 {
            let _ = limiter.check(&subject(&i.to_string()));
        }
        assert!(limiter.inner.len() <= 8, "{}", limiter.inner.len());
    }

    /// Through the trait the HTTP transport charges, an in-process limiter
    /// answers the same.
    #[tokio::test]
    async fn a_limiter_is_charged_asynchronously_too() {
        let limiter: std::sync::Arc<dyn AsyncRateLimiter> =
            std::sync::Arc::new(GovernorRateLimiter::per_second_burst(nz(1), nz(1)));
        let key = subject("alice");
        assert!(limiter.charge(&key).await.is_ok());
        assert!(limiter.charge(&key).await.is_err());
    }
}
