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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(feature = "governor")]
use governor::clock::{Clock, DefaultClock};
#[cfg(feature = "governor")]
use governor::{DefaultKeyedRateLimiter, Quota};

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

/// Boxed future returned by [`RateLimiter::check`] (keeps the trait
/// dyn-compatible for `Arc<dyn RateLimiter>`, mirroring [`AuthFuture`](crate::AuthFuture)).
pub type RateLimitFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Duration>> + Send + 'a>>;

/// A pluggable rate limiter (HTTP transport-level; mirrors
/// [`HttpAuthenticator`](crate::HttpAuthenticator)).
///
/// Async so distributed backends (Redis, Memcached, Envoy RLS) can check
/// shared buckets without blocking Tokio worker threads; in-process limiters
/// like [`GovernorRateLimiter`] resolve immediately via `std::future::ready`.
pub trait RateLimiter: Send + Sync {
    /// Charge one request against `key`. `Ok(())` admits it; `Err(retry_after)`
    /// rejects it, carrying the soonest a retry could succeed — the HTTP
    /// transport renders that as `429` + `Retry-After`.
    ///
    /// # Errors
    /// The soonest a retry could succeed, when the request is over budget.
    fn check<'a>(&'a self, key: &'a RateKey) -> RateLimitFuture<'a>;
}

/// How often (in checks) [`GovernorRateLimiter`] opportunistically shrinks its
/// per-key state map. `governor` never evicts on its own, so without this the
/// map grows with every distinct subject/IP ever seen; `retain_recent` drops
/// keys whose buckets have fully replenished (i.e. idle clients).
#[cfg(feature = "governor")]
const SHRINK_EVERY: usize = 1024;

/// Default upper bound on distinct keys tracked simultaneously by
/// [`GovernorRateLimiter`]. When full after reclaiming idle buckets, excess
/// distinct keys fall back to [`RateKey::Global`] so slow-period quotas cannot
/// grow memory unboundedly under an IP/subject flood.
#[cfg(feature = "governor")]
const DEFAULT_MAX_KEYS: usize = 65_536;

/// An in-process [GCRA](governor) rate limiter, keyed by [`RateKey`].
///
/// Each key gets an independent token bucket; the constructor sets the
/// steady-state rate and the burst allowance. Memory is bounded by opportunistic
/// [`retain_recent`](DefaultKeyedRateLimiter::retain_recent) +
/// [`shrink_to_fit`](DefaultKeyedRateLimiter::shrink_to_fit) and a key ceiling
/// ([`with_max_keys`](Self::with_max_keys), default 65,536).
#[cfg(feature = "governor")]
#[cfg_attr(docsrs, doc(cfg(feature = "governor")))]
pub struct GovernorRateLimiter {
    inner: DefaultKeyedRateLimiter<RateKey>,
    clock: DefaultClock,
    checks: AtomicUsize,
    max_keys: usize,
}

#[cfg(feature = "governor")]
impl core::fmt::Debug for GovernorRateLimiter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GovernorRateLimiter")
            .field("tracked_keys", &self.inner.len())
            .field("max_keys", &self.max_keys)
            .field(
                "checks",
                &self.checks.load(core::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "governor")]
impl GovernorRateLimiter {
    fn from_quota(quota: Quota) -> Self {
        Self {
            inner: DefaultKeyedRateLimiter::keyed(quota),
            clock: DefaultClock::default(),
            checks: AtomicUsize::new(0),
            max_keys: DEFAULT_MAX_KEYS,
        }
    }

    /// Cap the maximum number of distinct keys tracked in memory. When the
    /// table stays full after reclaiming idle keys, overflow traffic is charged
    /// against [`RateKey::Global`] so memory remains bounded.
    #[must_use]
    pub fn with_max_keys(mut self, max_keys: usize) -> Self {
        self.max_keys = max_keys.max(1);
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
    /// Synchronous in-process bucket check (zero-allocation fast path).
    ///
    /// # Errors
    /// The soonest a retry could succeed, when the request is over budget.
    pub fn check_now(&self, key: &RateKey) -> Result<(), Duration> {
        // Bound the keyed state map: `governor` doesn't evict, so periodically
        // reclaim keys whose buckets have refilled (idle clients) and release
        // excess bucket capacity.
        if (self.checks.fetch_add(1, Ordering::Relaxed)).is_multiple_of(SHRINK_EVERY) {
            self.inner.retain_recent();
            self.inner.shrink_to_fit();
        }
        let target = if self.inner.len() >= self.max_keys {
            self.inner.retain_recent();
            self.inner.shrink_to_fit();
            if self.inner.len() >= self.max_keys {
                &RateKey::Global
            } else {
                key
            }
        } else {
            key
        };
        match self.inner.check_key(target) {
            Ok(()) => Ok(()),
            Err(not_until) => Err(not_until.wait_time_from(self.clock.now())),
        }
    }
}

#[cfg(feature = "governor")]
impl RateLimiter for GovernorRateLimiter {
    fn check<'a>(&'a self, key: &'a RateKey) -> RateLimitFuture<'a> {
        Box::pin(std::future::ready(self.check_now(key)))
    }
}

#[cfg(all(test, feature = "governor"))]
mod tests {
    use super::*;

    fn nz(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    #[tokio::test]
    async fn admits_within_budget_then_rejects() {
        // burst of 2: two immediate checks pass, the third is over budget.
        let limiter = GovernorRateLimiter::per_second_burst(nz(1), nz(2));
        let key = RateKey::Ip("127.0.0.1".parse().unwrap());
        assert!(limiter.check(&key).await.is_ok());
        assert!(limiter.check(&key).await.is_ok());
        let retry = limiter.check(&key).await.expect_err("third over budget");
        assert!(retry > Duration::ZERO);
    }

    #[tokio::test]
    async fn keys_have_independent_buckets() {
        let limiter = GovernorRateLimiter::per_second_burst(nz(1), nz(1));
        let a = RateKey::Subject("alice".into());
        let b = RateKey::Subject("bob".into());
        assert!(limiter.check(&a).await.is_ok());
        // alice is now exhausted, but bob has his own bucket.
        assert!(limiter.check(&a).await.is_err());
        assert!(limiter.check(&b).await.is_ok());
    }
}
