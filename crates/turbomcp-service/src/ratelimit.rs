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
    use std::sync::atomic::{AtomicU64, Ordering};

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
    }

    const SHARDS: usize = 16;

    /// Sharded keyed state behind [`GovernorRateLimiter`](super::GovernorRateLimiter):
    /// spreads lock contention across 16 shards and evicts the oldest idle
    /// bucket in a shard when full instead of collapsing new callers into a
    /// single shared overflow bucket.
    pub(super) struct BoundedStore {
        shards: Vec<(Mutex<HashMap<RateKey, Bucket>>, usize)>,
    }

    impl BoundedStore {
        pub(super) fn new(max_keys: usize) -> Self {
            let max_keys = max_keys.max(1);
            let count = max_keys.min(SHARDS);
            let base = max_keys / count;
            let extra = max_keys % count;
            let shards = (0..count)
                .map(|i| {
                    let cap = base + usize::from(i < extra);
                    (Mutex::new(HashMap::new()), cap.max(1))
                })
                .collect();
            Self { shards }
        }

        fn shard_for(&self, key: &RateKey) -> &(Mutex<HashMap<RateKey, Bucket>>, usize) {
            use core::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            key.hash(&mut hasher);
            let idx = (hasher.finish() as usize) % self.shards.len();
            &self.shards[idx]
        }
    }

    impl StateStore for BoundedStore {
        type Key = RateKey;

        fn measure_and_replace<T, F, E>(&self, key: &RateKey, f: F) -> Result<T, E>
        where
            F: Fn(Option<Nanos>) -> Result<(T, Nanos), E>,
        {
            let (lock, cap) = self.shard_for(key);
            let mut buckets = lock.lock();
            if let Some(bucket) = buckets.get(key) {
                return bucket.measure(f);
            }
            if buckets.len() >= *cap {
                // Evict the bucket with the smallest `full_at` (most-idle) in
                // this shard so an attacker flooding distinct keys cannot lock
                // out legitimate new callers via a shared overflow bucket.
                if let Some(victim) = buckets
                    .iter()
                    .min_by_key(|(_, b)| b.full_at.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
                {
                    buckets.remove(&victim);
                }
            }
            buckets.entry(key.clone()).or_default().measure(f)
        }
    }

    impl ShrinkableKeyedStateStore<RateKey> for BoundedStore {
        fn retain_recent(&self, drop_below: Nanos) {
            let drop_below = drop_below.as_u64();
            for (shard, _) in &self.shards {
                shard
                    .lock()
                    .retain(|_, bucket| bucket.full_at.load(Ordering::Relaxed) > drop_below);
            }
        }

        fn shrink_to_fit(&self) {
            for (shard, _) in &self.shards {
                shard.lock().shrink_to_fit();
            }
        }

        fn len(&self) -> usize {
            self.shards.iter().map(|(s, _)| s.lock().len()).sum()
        }

        fn is_empty(&self) -> bool {
            self.shards.iter().all(|(s, _)| s.lock().is_empty())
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
/// While it is full, a key it doesn't hold shares one overflow bucket with
/// every other such key; the keys it holds keep their own.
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
                bounded::BoundedStore::new(DEFAULT_MAX_KEYS),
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
    /// table is full, a key it doesn't hold is charged to one overflow bucket
    /// shared by every such key, so a flood of fresh subjects or addresses
    /// costs memory up to this bound and no further, and the clients already
    /// in the table keep their own budgets.
    #[must_use]
    pub fn with_max_keys(mut self, max_keys: usize) -> Self {
        self.max_keys = max_keys.max(1);
        self.inner = governor::RateLimiter::new(
            self.quota,
            bounded::BoundedStore::new(self.max_keys),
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

    /// A full table evicts the most-idle bucket in its shard rather than
    /// collapsing every new legitimate caller into a single shared overflow
    /// bucket, while strictly respecting `max_keys`.
    #[test]
    fn a_full_table_keeps_the_buckets_it_holds() {
        let limiter = GovernorRateLimiter::per_second_burst(nz(1), nz(2)).with_max_keys(1);
        let held = subject("held");
        assert!(limiter.check(&held).is_ok());
        assert!(limiter.check(&subject("a")).is_ok());
        assert!(limiter.check(&subject("b")).is_ok());
        assert!(limiter.inner.len() <= 1);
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
