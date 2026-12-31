//! Webhook subscriptions, SSRF-hardened delivery, and TTL lifecycle.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use turbomcp_core::{CancellationToken, JsonRpcError, McpError, RequestContext, RequestId};
use turbomcp_service::spi::catch_panic;
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::errors::{self, DeliveryFailure};
use crate::signature::{self, SUBSCRIPTION_ID, WEBHOOK_ID, WEBHOOK_SIGNATURE, WEBHOOK_TIMESTAMP};
use crate::wire::{
    Arguments, ControlEnvelope, DeliveryStatus, EventOccurrence, RESULT_TYPE_COMPLETE,
    SubscribeResult, UnsubscribeParams,
};

use super::cursor::{arguments_value, canonical, now_rfc3339};
use super::hooks::{EventSource, SourceRequest, SubscriptionContext};

/// Retry bounds for webhook deliveries.
#[derive(Clone, Debug)]
pub struct WebhookRetry {
    /// Maximum attempts per event, including the first.
    pub max_attempts: u32,
    /// Maximum elapsed time spent retrying one event.
    pub max_elapsed: Duration,
    /// First backoff.
    pub initial_backoff: Duration,
    /// Backoff ceiling.
    pub max_backoff: Duration,
}

impl Default for WebhookRetry {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            max_elapsed: Duration::from_secs(15 * 60),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
        }
    }
}

/// Webhook delivery configuration.
///
/// Defaults are production-safe: HTTPS only, globally routable destinations
/// only, endpoint verification by challenge with per-host rate limiting, a
/// 30-second minimum TTL floor, and a 30-minute TTL cap. No-expiry
/// subscriptions (`ttlMs: null`) are never granted by this in-memory
/// implementation because SEP-3415 requires durable storage to persist them
/// across restarts. The `insecure_*` switches exist for tests and must never
/// be used for a public server.
#[derive(Clone, Debug)]
pub struct WebhookConfig {
    /// TTL granted when `ttlMs` is omitted or `null`.
    pub default_ttl: Duration,
    /// Longest finite TTL the server grants. `None` means no upper cap beyond
    /// the client's finite suggestion.
    pub max_ttl: Option<Duration>,
    /// Deprecated: no-expiry subscriptions require durable storage and are
    /// never granted by this in-memory webhook service.
    #[deprecated(
        since = "4.1.0",
        note = "no-expiry subscriptions require durable storage and are ignored by the in-memory webhook service"
    )]
    pub allow_no_expiry: bool,
    /// Total webhook subscriptions.
    pub max_subscriptions: usize,
    /// Webhook subscriptions per authenticated principal.
    pub max_subscriptions_per_principal: usize,
    /// Pending deliveries per subscription before a gap is signalled.
    pub max_pending_per_subscription: usize,
    /// Concurrent deliveries per subscription.
    pub max_concurrent_deliveries: usize,
    /// Default delay between source polls for poll-backed event types.
    pub poll_interval: Duration,
    /// Callback URL prefixes verified without a challenge.
    pub allowed_url_prefixes: Vec<String>,
    /// Whether to look for `/.well-known/mcp-webhook-receiver.json`.
    pub verify_well_known: bool,
    /// Per-request timeout for verification and delivery.
    pub request_timeout: Duration,
    /// Retry bounds.
    pub retry: WebhookRetry,
    /// Permit `http://` callbacks. Tests only.
    pub insecure_allow_http: bool,
    /// Permit loopback/private/link-local callback addresses. Tests only.
    pub insecure_allow_private_networks: bool,
    /// Skip endpoint verification. Tests only.
    pub insecure_skip_verification: bool,
}

impl Default for WebhookConfig {
    #[allow(deprecated)]
    fn default() -> Self {
        Self {
            default_ttl: Duration::from_secs(5 * 60),
            max_ttl: Some(Duration::from_secs(30 * 60)),
            allow_no_expiry: false,
            max_subscriptions: 10_000,
            max_subscriptions_per_principal: 256,
            max_pending_per_subscription: 1_000,
            max_concurrent_deliveries: 8,
            poll_interval: Duration::from_secs(1),
            allowed_url_prefixes: Vec::new(),
            verify_well_known: true,
            request_timeout: Duration::from_secs(5),
            retry: WebhookRetry::default(),
            insecure_allow_http: false,
            insecure_allow_private_networks: false,
            insecure_skip_verification: false,
        }
    }
}

impl WebhookConfig {
    /// Production-safe defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the default and maximum finite TTLs.
    #[must_use]
    pub fn with_ttl(mut self, default_ttl: Duration, max_ttl: Option<Duration>) -> Self {
        self.default_ttl = default_ttl;
        self.max_ttl = max_ttl;
        self
    }

    /// Deprecated: no-expiry subscriptions require durable storage and are
    /// ignored by this in-memory implementation.
    #[deprecated(
        since = "4.1.0",
        note = "no-expiry subscriptions require durable storage and are ignored by the in-memory webhook service"
    )]
    #[allow(deprecated)]
    #[must_use]
    pub fn allow_no_expiry(mut self, allow: bool) -> Self {
        self.allow_no_expiry = allow;
        self
    }

    /// Set the default delay between source polls for poll-backed event
    /// types (default 1 second).
    #[must_use]
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Add a callback URL prefix that is verified without a challenge.
    #[must_use]
    pub fn allow_url_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.allowed_url_prefixes.push(prefix.into());
        self
    }

    /// Explicitly permit non-HTTPS, private-network, and unverified
    /// callbacks. This disables SSRF and anti-flooding protections and is
    /// intended only for local tests.
    #[must_use]
    pub fn insecure_for_tests(mut self) -> Self {
        self.insecure_allow_http = true;
        self.insecure_allow_private_networks = true;
        self.insecure_skip_verification = true;
        self
    }
}

struct EntryStatus {
    position: Option<String>,
    done: bool,
}

#[derive(Default)]
struct Watermark {
    next_seq: u64,
    entries: BTreeMap<u64, EntryStatus>,
    current: Option<String>,
}

impl Watermark {
    fn enqueue(&mut self, position: Option<String>) -> (u64, Option<String>) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        let safe = self.current.clone();
        self.entries.insert(
            seq,
            EntryStatus {
                position,
                done: false,
            },
        );
        (seq, safe)
    }

    fn complete(&mut self, seq: u64) {
        if let Some(entry) = self.entries.get_mut(&seq) {
            entry.done = true;
        }
        while self
            .entries
            .first_key_value()
            .is_some_and(|(_, entry)| entry.done)
        {
            let (_, entry) = self.entries.pop_first().expect("checked non-empty");
            if let Some(position) = entry.position {
                self.current = Some(position);
            }
        }
    }
}

struct DeliveryState {
    active: AtomicBool,
    suspended: AtomicBool,
    consecutive_failures: AtomicU32,
    pending: AtomicUsize,
    gap_queued: AtomicBool,
    last_delivery_at: Mutex<Option<String>>,
    last_error: Mutex<Option<String>>,
    failed_since: Mutex<Option<String>>,
    throttled_until: Mutex<Option<Instant>>,
    watermark: Mutex<Watermark>,
    resume: Notify,
}

impl DeliveryState {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(true),
            suspended: AtomicBool::new(false),
            consecutive_failures: AtomicU32::new(0),
            pending: AtomicUsize::new(0),
            gap_queued: AtomicBool::new(false),
            last_delivery_at: Mutex::new(None),
            last_error: Mutex::new(None),
            failed_since: Mutex::new(None),
            throttled_until: Mutex::new(None),
            watermark: Mutex::new(Watermark::default()),
            resume: Notify::new(),
        }
    }

    fn set_throttled_until(&self, until: Instant) {
        let mut slot = self.throttled_until.lock();
        if slot.is_none_or(|existing| until > existing) {
            *slot = Some(until);
        }
    }

    fn clear_expired_throttle(&self) {
        let mut slot = self.throttled_until.lock();
        if slot.is_some_and(|until| until <= Instant::now()) {
            *slot = None;
        }
    }

    // An overloaded source can produce gaps faster than the delivery worker
    // can post them. Keep the first missing position until the worker takes it.
    fn enqueue_gap(
        &self,
        tx: &mpsc::UnboundedSender<DeliveryJob>,
        cursor: impl FnOnce() -> String,
    ) {
        if self.gap_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = tx.send(DeliveryJob::Control {
            envelope: ControlEnvelope::Gap { cursor: cursor() },
            id: format!("msg_gap_{}", random_id()),
        });
    }

    fn reactivate(&self) {
        self.active.store(true, Ordering::Release);
        self.suspended.store(false, Ordering::Release);
        self.consecutive_failures.store(0, Ordering::Release);
        *self.failed_since.lock() = None;
        self.resume.notify_waiters();
    }

    fn record_success(&self) {
        self.active.store(true, Ordering::Release);
        self.suspended.store(false, Ordering::Release);
        self.consecutive_failures.store(0, Ordering::Release);
        *self.last_delivery_at.lock() = Some(now_rfc3339());
        *self.last_error.lock() = None;
        *self.failed_since.lock() = None;
    }

    fn record_failure(&self, reason: DeliveryFailure) -> bool {
        let failures = self.consecutive_failures.fetch_add(1, Ordering::AcqRel) + 1;
        *self.last_error.lock() = Some(reason.as_str().to_owned());
        let mut failed_since = self.failed_since.lock();
        if failed_since.is_none() {
            *failed_since = Some(now_rfc3339());
        }
        if failures >= 10 {
            self.suspended.store(true, Ordering::Release);
            self.active.store(false, Ordering::Release);
            return true;
        }
        false
    }

    fn status(&self) -> DeliveryStatus {
        let now = Instant::now();
        let (throttled, retry_after_ms) = match *self.throttled_until.lock() {
            Some(until) if until > now => {
                let remaining = until
                    .saturating_duration_since(now)
                    .as_millis()
                    .max(1)
                    .min(u128::from(u64::MAX)) as u64;
                (Some(true), Some(remaining))
            }
            _ => (None, None),
        };
        DeliveryStatus {
            active: self.active.load(Ordering::Acquire),
            last_delivery_at: self.last_delivery_at.lock().clone(),
            last_error: self.last_error.lock().clone(),
            throttled,
            retry_after_ms,
            failed_since: self.failed_since.lock().clone(),
        }
    }
}

struct OutboundRateLimiter {
    interval: Duration,
    next_available: Instant,
}

impl OutboundRateLimiter {
    fn new(rate_per_sec: u32) -> Self {
        let nanos = 1_000_000_000u64 / u64::from(rate_per_sec.max(1));
        Self {
            interval: Duration::from_nanos(nanos.max(1)),
            next_available: Instant::now(),
        }
    }

    fn reserve(&mut self) -> Duration {
        let now = Instant::now();
        if self.next_available <= now {
            self.next_available = now + self.interval;
            Duration::ZERO
        } else {
            let wait = self.next_available.saturating_duration_since(now);
            self.next_available += self.interval;
            wait
        }
    }
}

struct VerificationBucket {
    tokens: u32,
    last_refill: Instant,
    last_seen: Instant,
}

impl VerificationBucket {
    fn new(burst: u32, now: Instant) -> Self {
        Self {
            tokens: burst,
            last_refill: now,
            last_seen: now,
        }
    }

    fn try_acquire(&mut self, burst: u32, refill_interval: Duration, now: Instant) -> bool {
        self.last_seen = now;
        let elapsed = now.saturating_duration_since(self.last_refill);
        let interval_nanos = refill_interval.as_nanos().max(1);
        let gained = (elapsed.as_nanos() / interval_nanos).min(u128::from(burst)) as u32;
        if gained > 0 {
            self.tokens = self.tokens.saturating_add(gained).min(burst);
            let advance_nanos = (u128::from(gained) * interval_nanos).min(u128::from(u64::MAX));
            self.last_refill += Duration::from_nanos(advance_nanos as u64);
        }
        if self.tokens > 0 {
            self.tokens -= 1;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
struct WebhookDnsResolver {
    allow_private: bool,
}

impl reqwest::dns::Resolve for WebhookDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addresses: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "DNS returned no addresses for webhook target",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            if !allow_private
                && addresses
                    .iter()
                    .any(|address| !is_globally_routable(address.ip()))
            {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "webhook target resolves to a non-globally-routable IP address",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

struct PendingDelivery {
    seq: u64,
    event: EventOccurrence,
    webhook_id: String,
}

enum DeliveryJob {
    Event(PendingDelivery),
    Control {
        envelope: ControlEnvelope,
        id: String,
    },
}

/// A live webhook subscription.
pub(crate) struct WebhookSubscription {
    pub(crate) id: String,
    pub(crate) principal: String,
    pub(crate) name: String,
    pub(crate) url: Url,
    pub(crate) source: Arc<dyn EventSource>,
    pub(crate) context: RwLock<SubscriptionContext>,
    pub(crate) max_age_ms: Option<u64>,
    /// Serializes replay/fanout enqueue order for this subscription.
    pub(crate) enqueue_gate: Arc<tokio::sync::Mutex<()>>,
    poll_cursor: Mutex<Option<String>>,
    secret: Mutex<Zeroizing<Vec<u8>>>,
    previous_secret: Mutex<Option<(Zeroizing<Vec<u8>>, Instant)>>,
    refresh_before: Mutex<Option<String>>,
    expires_at: Mutex<Option<Instant>>,
    generation: AtomicU64,
    state: Arc<DeliveryState>,
    outbound_limiter: Option<Mutex<OutboundRateLimiter>>,
    tx: mpsc::UnboundedSender<DeliveryJob>,
    cancel: CancellationToken,
}

impl WebhookSubscription {
    pub(crate) fn context_snapshot(&self) -> SubscriptionContext {
        self.context.read().clone()
    }

    fn secrets(&self) -> Vec<Zeroizing<Vec<u8>>> {
        let mut secrets = vec![self.secret.lock().clone()];
        if let Some((previous, until)) = self.previous_secret.lock().as_ref()
            && *until > Instant::now()
        {
            secrets.push(previous.clone());
        }
        secrets
    }

    fn rotate_secret(&self, secret: Zeroizing<Vec<u8>>) {
        let mut previous = self.previous_secret.lock();
        let mut current = self.secret.lock();
        if *current != secret {
            *previous = Some((
                core::mem::replace(&mut *current, secret),
                Instant::now() + Duration::from_secs(300),
            ));
        }
    }

    /// Enqueue one event. The payload cursor is the safe watermark *before*
    /// this event; its own position becomes persistable only once every
    /// earlier event is acknowledged or abandoned.
    pub(crate) fn enqueue(&self, mut event: EventOccurrence, max_pending: usize) {
        let replay = self.source.supports_replay();
        if self
            .state
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < max_pending).then(|| count + 1)
            })
            .is_err()
        {
            self.state.enqueue_gap(&self.tx, || {
                self.state
                    .watermark
                    .lock()
                    .current
                    .clone()
                    .unwrap_or_default()
            });
            return;
        }
        let position = replay.then(|| event.cursor.clone()).flatten();
        let (seq, safe_cursor) = self.state.watermark.lock().enqueue(position);
        event.cursor = if replay { safe_cursor } else { None };
        if self
            .tx
            .send(DeliveryJob::Event(PendingDelivery {
                seq,
                event,
                webhook_id: format!("msg_{}", random_id()),
            }))
            .is_err()
        {
            self.state.pending.fetch_sub(1, Ordering::AcqRel);
            self.state.watermark.lock().complete(seq);
        }
    }

    fn send_control(&self, envelope: ControlEnvelope) {
        let kind = match envelope {
            ControlEnvelope::Verification { .. } => "verification",
            ControlEnvelope::Gap { cursor } => return self.state.enqueue_gap(&self.tx, || cursor),
            ControlEnvelope::Terminated { .. } => "terminated",
        };
        let _ = self.tx.send(DeliveryJob::Control {
            envelope,
            id: format!("msg_{kind}_{}", random_id()),
        });
    }
}

/// All webhook state for one extension instance.
pub(crate) struct WebhookService {
    config: WebhookConfig,
    limits: WebhookLimits,
    http_client: reqwest::Client,
    subscriptions: Mutex<HashMap<String, Arc<WebhookSubscription>>>,
    verified: Mutex<HashMap<(String, String), Instant>>,
    well_known: Mutex<HashMap<String, (Instant, Vec<String>)>>,
    verification_buckets: Mutex<HashMap<String, VerificationBucket>>,
    delivery_gate: Arc<tokio::sync::Mutex<()>>,
}

/// Additive webhook rate-limit and TTL-floor settings, separate from
/// [`WebhookConfig`] to preserve 4.0.x exhaustive struct-literal compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebhookLimits {
    min_ttl: Duration,
    max_deliveries_per_second: Option<u32>,
    verification_burst_per_host: u32,
    verification_refill_interval: Duration,
}

impl Default for WebhookLimits {
    fn default() -> Self {
        Self {
            min_ttl: Duration::from_secs(30),
            max_deliveries_per_second: None,
            verification_burst_per_host: 5,
            verification_refill_interval: Duration::from_secs(6),
        }
    }
}

impl WebhookLimits {
    /// Production-safe defaults (30s minimum TTL, no outbound rate limit,
    /// verification burst 5 refilling every 6 seconds per host).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the minimum finite TTL floor (default 30 seconds).
    #[must_use]
    pub fn with_min_ttl(mut self, min_ttl: Duration) -> Self {
        self.min_ttl = min_ttl;
        self
    }

    /// Configure an optional per-subscription outbound delivery rate limit in
    /// deliveries per second.
    #[must_use]
    pub fn with_max_deliveries_per_second(mut self, rate: Option<u32>) -> Self {
        self.max_deliveries_per_second = rate.map(|r| r.max(1));
        self
    }

    /// Set the per-destination-host verification rate limit (burst capacity
    /// and token refill interval).
    #[must_use]
    pub fn with_verification_rate_limit(mut self, burst: u32, refill_interval: Duration) -> Self {
        self.verification_burst_per_host = burst.max(1);
        self.verification_refill_interval = refill_interval.max(Duration::from_millis(1));
        self
    }

    /// Minimum finite TTL floor.
    #[must_use]
    pub fn min_ttl(&self) -> Duration {
        self.min_ttl
    }

    /// Optional per-subscription outbound delivery rate limit (deliveries/sec).
    #[must_use]
    pub fn max_deliveries_per_second(&self) -> Option<u32> {
        self.max_deliveries_per_second
    }

    /// Burst capacity for per-destination-host verification challenges.
    #[must_use]
    pub fn verification_burst_per_host(&self) -> u32 {
        self.verification_burst_per_host
    }

    /// Refill interval for one verification token per destination host.
    #[must_use]
    pub fn verification_refill_interval(&self) -> Duration {
        self.verification_refill_interval
    }
}

/// A subscription request after URL and secret validation.
pub(crate) struct PreparedSubscribe<'a> {
    pub(crate) source: Arc<dyn EventSource>,
    pub(crate) name: &'a str,
    pub(crate) arguments: Arguments,
    pub(crate) context: &'a RequestContext,
    pub(crate) url: Url,
    pub(crate) secret: Zeroizing<Vec<u8>>,
    pub(crate) ttl_ms: Option<Option<u64>>,
    pub(crate) max_age_ms: Option<u64>,
    /// Safe response watermark, at or before every initial event.
    pub(crate) initial_cursor: Option<String>,
    /// Where the poll loop resumes; never exposed as a response watermark.
    pub(crate) resume_cursor: Option<String>,
    pub(crate) initial_events: Vec<EventOccurrence>,
    pub(crate) truncated: bool,
    /// For emit-only types, the ring to snapshot atomically with
    /// registration. The snapshot cursor/response watermark is computed
    /// from the ring's sequence positions.
    pub(crate) ring_replay: Option<super::RingReplay>,
    /// Whether the caller already ran `source.authorize` for this request.
    pub(crate) pre_authorized: bool,
}

enum InsertOutcome {
    Inserted,
    Existing(Arc<WebhookSubscription>),
}

fn check_limits_locked(
    subscriptions: &HashMap<String, Arc<WebhookSubscription>>,
    config: &WebhookConfig,
    principal: &str,
) -> Result<(), McpError> {
    if subscriptions.len() >= config.max_subscriptions {
        return Err(errors::resource_exhausted(
            "subscriptions",
            Some(config.max_subscriptions),
        ));
    }
    let per_principal = subscriptions
        .values()
        .filter(|subscription| subscription.principal == principal)
        .count();
    if per_principal >= config.max_subscriptions_per_principal {
        return Err(errors::resource_exhausted(
            "subscriptions",
            Some(config.max_subscriptions_per_principal),
        ));
    }
    Ok(())
}

impl WebhookService {
    #[cfg(test)]
    pub(crate) fn new(config: WebhookConfig, delivery_gate: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self::with_limits(config, WebhookLimits::default(), delivery_gate)
    }

    pub(crate) fn with_limits(
        config: WebhookConfig,
        limits: WebhookLimits,
        delivery_gate: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(WebhookDnsResolver {
                allow_private: config.insecure_allow_private_networks,
            }))
            .build()
            .expect("webhook reqwest::Client builder must succeed with default rustls config");
        Self {
            config,
            limits,
            http_client,
            subscriptions: Mutex::new(HashMap::new()),
            verified: Mutex::new(HashMap::new()),
            well_known: Mutex::new(HashMap::new()),
            verification_buckets: Mutex::new(HashMap::new()),
            delivery_gate,
        }
    }

    pub(crate) fn config(&self) -> &WebhookConfig {
        &self.config
    }

    /// Create or refresh the subscription identified by
    /// `(principal, url, name, arguments)`.
    pub(crate) async fn subscribe(
        self: &Arc<Self>,
        prepared: PreparedSubscribe<'_>,
    ) -> Result<SubscribeResult, McpError> {
        let principal = prepared
            .context
            .identity
            .principal_key()
            .filter(|_| prepared.context.identity.is_authenticated())
            .ok_or_else(|| {
                errors::forbidden("webhook delivery requires an authenticated principal")
            })?;
        let id = subscription_id(
            &principal,
            &prepared.url,
            prepared.name,
            &prepared.arguments,
        );
        let existing = self.subscriptions.lock().get(&id).cloned();
        let sub_ctx = SubscriptionContext {
            name: prepared.name.to_owned(),
            arguments: prepared.arguments.clone(),
            principal: Some(principal.clone()),
            subscription_id: Some(RequestId::String(id.clone())),
            request: prepared.context.clone(),
        };
        if !prepared.pre_authorized
            && let Err(error) = prepared.source.authorize(&sub_ctx).await
        {
            if let Some(existing) = existing {
                self.terminate(&existing.id, errors::wire_error(&error))
                    .await;
            }
            return Err(error);
        }
        if let Some(existing) = existing {
            return Ok(self.refresh_existing(
                existing,
                prepared.secret,
                prepared.ttl_ms,
                prepared.context,
            ));
        }

        self.check_subscription_limits(&principal)?;
        self.verify_endpoint(&principal, &prepared.url, &prepared.secret, &id)
            .await?;

        let ttl = self.grant_ttl(prepared.ttl_ms);
        let refresh_before = ttl.and_then(refresh_deadline);
        let (tx, rx) = mpsc::unbounded_channel();
        let subscription = Arc::new(WebhookSubscription {
            id: id.clone(),
            principal: principal.clone(),
            name: prepared.name.to_owned(),
            url: prepared.url.clone(),
            source: Arc::clone(&prepared.source),
            context: RwLock::new(sub_ctx),
            max_age_ms: prepared.max_age_ms,
            enqueue_gate: Arc::new(tokio::sync::Mutex::new(())),
            poll_cursor: Mutex::new(prepared.resume_cursor.clone()),
            secret: Mutex::new(prepared.secret.clone()),
            previous_secret: Mutex::new(None),
            refresh_before: Mutex::new(refresh_before.clone()),
            expires_at: Mutex::new(ttl.map(|ttl| Instant::now() + ttl)),
            generation: AtomicU64::new(0),
            state: Arc::new(DeliveryState::new()),
            outbound_limiter: self
                .limits
                .max_deliveries_per_second
                .map(|rate| Mutex::new(OutboundRateLimiter::new(rate))),
            tx,
            cancel: CancellationToken::new(),
        });
        // The watermark starts at the safe response cursor. The ring replay
        // branch may advance it to the snapshot position below.
        subscription
            .state
            .watermark
            .lock()
            .current
            .clone_from(&prepared.initial_cursor);

        let mut response_cursor = prepared.initial_cursor.clone();
        let mut response_truncated = prepared.truncated;

        if let Some(replay) = prepared.ring_replay {
            // The enqueue gate is taken before registration, so a fanout
            // that observes the new subscription cannot enqueue ahead of
            // the replay snapshot.
            let enqueue_guard = Arc::clone(&subscription.enqueue_gate).lock_owned().await;
            let replay_events;
            {
                let _gate = self.delivery_gate.lock().await;
                let read = replay
                    .event
                    .ring
                    .lock()
                    .read(replay.cursor.as_deref(), replay.max_age_ms, None)
                    .map_err(|_| McpError::invalid_params("invalid event cursor"))?;
                if replay.event.source.supports_replay() {
                    response_cursor = if read.events.is_empty() {
                        read.cursor.clone()
                    } else {
                        let first = read.events.first().expect("non-empty").0;
                        Some(super::cursor::Cursor::encode(
                            replay.epoch,
                            &replay.name,
                            first.saturating_sub(1),
                        ))
                    };
                    response_truncated = read.truncated;
                    *subscription.poll_cursor.lock() = read.cursor.clone();
                } else {
                    response_cursor = None;
                    response_truncated = false;
                    *subscription.poll_cursor.lock() = None;
                }
                subscription.state.watermark.lock().current = response_cursor.clone();
                replay_events = read.events;
                match self.insert_subscription(&subscription)? {
                    InsertOutcome::Inserted => {}
                    InsertOutcome::Existing(existing) => {
                        drop(enqueue_guard);
                        return Ok(self.refresh_existing(
                            existing,
                            prepared.secret,
                            prepared.ttl_ms,
                            prepared.context,
                        ));
                    }
                }
            }
            let sub_ctx = subscription.context_snapshot();
            prepared.source.on_subscribe(&sub_ctx).await;
            let shaped = super::shape_ring_replay(
                &subscription.source,
                &sub_ctx,
                replay_events,
                replay.epoch,
                &replay.name,
            )
            .await;
            for result in shaped {
                match result {
                    Ok(event) => {
                        subscription.enqueue(event, self.config.max_pending_per_subscription);
                    }
                    Err(error) => {
                        tracing::warn!(
                            subscription_id = %id,
                            event = %replay.name,
                            error = %error,
                            "transient transform error during webhook replay; skipping occurrence"
                        );
                    }
                }
            }
            drop(enqueue_guard);
            self.spawn_worker(&subscription, rx);
        } else {
            // A poll-backed source owns its replay. Enqueue before the
            // subscription is visible so fanout cannot reorder behind it.
            let sub_ctx = subscription.context_snapshot();
            prepared.source.on_subscribe(&sub_ctx).await;
            for event in prepared.initial_events {
                subscription.enqueue(event, self.config.max_pending_per_subscription);
            }
            match self.insert_subscription(&subscription) {
                Ok(InsertOutcome::Inserted) => {}
                Ok(InsertOutcome::Existing(existing)) => {
                    prepared.source.on_unsubscribe(&sub_ctx).await;
                    return Ok(self.refresh_existing(
                        existing,
                        prepared.secret,
                        prepared.ttl_ms,
                        prepared.context,
                    ));
                }
                Err(error) => {
                    prepared.source.on_unsubscribe(&sub_ctx).await;
                    return Err(error);
                }
            }
            self.spawn_worker(&subscription, rx);
        }
        self.schedule_expiry(&subscription, ttl, 0);

        Ok(SubscribeResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            id,
            refresh_before,
            cursor: response_cursor,
            truncated: response_truncated,
            delivery_status: None,
        })
    }

    fn refresh_existing(
        self: &Arc<Self>,
        existing: Arc<WebhookSubscription>,
        secret: Zeroizing<Vec<u8>>,
        ttl_ms: Option<Option<u64>>,
        fresh_request: &RequestContext,
    ) -> SubscribeResult {
        // The status reports the state the refresh reactivates from, so
        // capture it before clearing suspension.
        let status = existing.state.status();
        let ttl = self.grant_ttl(ttl_ms);
        // Update stored RequestContext so subsequent deliveries/polls see the
        // refreshed caller identity, claims, and metadata.
        existing.context.write().request = fresh_request.clone();
        existing.rotate_secret(secret);
        let generation = existing.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *existing.expires_at.lock() = ttl.map(|ttl| Instant::now() + ttl);
        *existing.refresh_before.lock() = ttl.and_then(refresh_deadline);
        existing.state.reactivate();
        self.schedule_expiry(&existing, ttl, generation);
        let cursor = existing.state.watermark.lock().current.clone();
        SubscribeResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            id: existing.id.clone(),
            refresh_before: existing.refresh_before.lock().clone(),
            cursor,
            truncated: false,
            delivery_status: Some(status),
        }
    }

    fn insert_subscription(
        &self,
        subscription: &Arc<WebhookSubscription>,
    ) -> Result<InsertOutcome, McpError> {
        let mut subscriptions = self.subscriptions.lock();
        if let Some(existing) = subscriptions.get(&subscription.id) {
            return Ok(InsertOutcome::Existing(Arc::clone(existing)));
        }
        check_limits_locked(&subscriptions, &self.config, &subscription.principal)?;
        subscriptions.insert(subscription.id.clone(), Arc::clone(subscription));
        Ok(InsertOutcome::Inserted)
    }

    fn spawn_worker(
        self: &Arc<Self>,
        subscription: &Arc<WebhookSubscription>,
        rx: mpsc::UnboundedReceiver<DeliveryJob>,
    ) {
        let worker = tokio::spawn(run_worker(
            Arc::downgrade(self),
            Arc::clone(subscription),
            rx,
        ));
        // The worker owns itself through the subscription; dropping the join
        // handle detaches it. Cancellation and channel close stop it.
        drop(worker);
    }

    pub(crate) async fn unsubscribe(
        &self,
        context: &RequestContext,
        params: UnsubscribeParams,
    ) -> Result<(), McpError> {
        let principal = context
            .identity
            .principal_key()
            .filter(|_| context.identity.is_authenticated())
            .ok_or_else(|| {
                errors::forbidden("webhook delivery requires an authenticated principal")
            })?;
        let url = parse_callback_url(&params.delivery.url, &self.config)?;
        let id = subscription_id(&principal, &url, &params.name, &params.arguments);
        let removed = self.subscriptions.lock().remove(&id);
        let Some(subscription) = removed else {
            return Err(errors::not_found(
                "subscription",
                "no webhook subscription matches this key",
            ));
        };
        subscription.cancel.cancel();
        let sub_ctx = subscription.context_snapshot();
        subscription.source.on_unsubscribe(&sub_ctx).await;
        Ok(())
    }

    /// Terminate a subscription because authorization or its event type
    /// changed, after attempting the `terminated` control envelope.
    pub(crate) async fn terminate(&self, id: &str, error: JsonRpcError) {
        let removed = self.subscriptions.lock().remove(id);
        let Some(subscription) = removed else {
            return;
        };
        subscription.send_control(ControlEnvelope::Terminated { error });
        let sub_ctx = subscription.context_snapshot();
        subscription.source.on_unsubscribe(&sub_ctx).await;
        // Let the worker flush the control envelope before it stops. The
        // worker exits on its own after sending `terminated`.
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<WebhookSubscription>> {
        self.subscriptions.lock().get(id).cloned()
    }

    pub(crate) fn ids(&self) -> Vec<String> {
        self.subscriptions.lock().keys().cloned().collect()
    }

    /// Snapshot webhook subscriptions for `name`. The caller holds the
    /// extension's delivery gate so the snapshot is ordered with emit-only
    /// ring appends and subscription registration.
    pub(crate) fn targets_for(&self, name: &str) -> Vec<Arc<WebhookSubscription>> {
        self.subscriptions
            .lock()
            .values()
            .filter(|subscription| subscription.name == name)
            .cloned()
            .collect()
    }

    fn check_subscription_limits(&self, principal: &str) -> Result<(), McpError> {
        let subscriptions = self.subscriptions.lock();
        check_limits_locked(&subscriptions, &self.config, principal)
    }

    fn grant_ttl(&self, requested: Option<Option<u64>>) -> Option<Duration> {
        // In-memory storage cannot persist no-expiry subscriptions across
        // restarts (SEP-3415), so `ttlMs: null` falls back to `default_ttl`.
        let requested = match requested {
            None | Some(None) => self.config.default_ttl,
            Some(Some(ms)) => Duration::from_millis(ms),
        };
        let min_ttl = self
            .config
            .max_ttl
            .map_or(self.limits.min_ttl, |max| self.limits.min_ttl.min(max));
        let clamped = requested.max(min_ttl);
        Some(match self.config.max_ttl {
            Some(max) => clamped.min(max),
            None => clamped,
        })
    }

    fn schedule_expiry(
        self: &Arc<Self>,
        subscription: &Arc<WebhookSubscription>,
        ttl: Option<Duration>,
        generation: u64,
    ) {
        let Some(ttl) = ttl else {
            return;
        };
        let weak = Arc::downgrade(self);
        let sub_weak = Arc::downgrade(subscription);
        let id = subscription.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            let Some(service) = weak.upgrade() else {
                return;
            };
            let Some(expected) = sub_weak.upgrade() else {
                return;
            };
            let removed = {
                let mut subscriptions = service.subscriptions.lock();
                let Some(current) = subscriptions.get(&id) else {
                    return;
                };
                if !Arc::ptr_eq(current, &expected)
                    || current.generation.load(Ordering::Acquire) != generation
                {
                    return;
                }
                subscriptions.remove(&id).expect("checked present")
            };
            removed.cancel.cancel();
            let sub_ctx = removed.context_snapshot();
            removed.source.on_unsubscribe(&sub_ctx).await;
        });
    }

    fn check_verification_rate(&self, url: &Url) -> Result<(), McpError> {
        const MAX_VERIFICATION_HOSTS: usize = 4096;

        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let port = url.port_or_known_default().unwrap_or(443);
        let key = format!("{host}:{port}");
        let burst = self.limits.verification_burst_per_host.max(1);
        let refill = self
            .limits
            .verification_refill_interval
            .max(Duration::from_millis(1));
        let now = Instant::now();
        let mut buckets = self.verification_buckets.lock();
        if !buckets.contains_key(&key)
            && buckets.len() >= MAX_VERIFICATION_HOSTS
            && let Some(oldest) = buckets
                .iter()
                .min_by_key(|(_, bucket)| bucket.last_seen)
                .map(|(k, _)| k.clone())
        {
            buckets.remove(&oldest);
        }
        let bucket = buckets
            .entry(key)
            .or_insert_with(|| VerificationBucket::new(burst, now));
        if bucket.try_acquire(burst, refill, now) {
            Ok(())
        } else {
            Err(errors::resource_exhausted(
                "verification_rate",
                Some(burst as usize),
            ))
        }
    }

    async fn verify_endpoint(
        &self,
        principal: &str,
        url: &Url,
        secret: &[u8],
        subscription_id: &str,
    ) -> Result<(), McpError> {
        const VERIFIED_TTL: Duration = Duration::from_secs(24 * 60 * 60);
        const MAX_VERIFIED_CACHE: usize = 4096;

        if self.config.insecure_skip_verification {
            return Ok(());
        }
        let key = (principal.to_owned(), url.as_str().to_owned());
        if let Some(verified) = self.verified.lock().get(&key)
            && verified.elapsed() < VERIFIED_TTL
        {
            return Ok(());
        }
        let allowed = self
            .config
            .allowed_url_prefixes
            .iter()
            .any(|prefix| url_matches_prefix(url, prefix));
        if !allowed {
            // Rate-limit outbound verification probes (`/.well-known` and
            // challenge POSTs) per destination `(host, port)` to prevent
            // reflection/amplification floods.
            self.check_verification_rate(url)?;
        }
        let well_known = if allowed {
            false
        } else if self.config.verify_well_known {
            self.well_known_allows(url).await
        } else {
            false
        };
        if !allowed && !well_known {
            self.challenge(url, secret, subscription_id).await?;
        }
        let mut cache = self.verified.lock();
        if cache.len() >= MAX_VERIFIED_CACHE {
            cache.retain(|_, at| at.elapsed() < VERIFIED_TTL);
            if cache.len() >= MAX_VERIFIED_CACHE
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, Instant::now());
        Ok(())
    }

    async fn well_known_allows(&self, url: &Url) -> bool {
        const WELL_KNOWN_TTL: Duration = Duration::from_secs(5 * 60);
        const MAX_WELL_KNOWN_CACHE: usize = 1024;

        let origin = url.origin().ascii_serialization();
        let matches_any = |prefixes: &[String]| -> bool {
            prefixes.iter().any(|prefix| {
                let full_prefix = format!("{origin}{prefix}");
                url_matches_prefix(url, &full_prefix)
            })
        };
        let now = Instant::now();
        if let Some((expires_at, prefixes)) = self.well_known.lock().get(&origin)
            && *expires_at > now
        {
            return matches_any(prefixes);
        }
        let mut document = match origin.parse::<Url>() {
            Ok(origin) => origin,
            Err(_) => return false,
        };
        document.set_path("/.well-known/mcp-webhook-receiver.json");
        document.set_query(None);
        document.set_fragment(None);
        let Ok(response) = self
            .send_http(
                &document,
                "GET",
                Vec::new(),
                Vec::new(),
                self.config.request_timeout,
                true,
            )
            .await
        else {
            return false;
        };
        if !(200..300).contains(&response.status) {
            return false;
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(&response.body) else {
            return false;
        };
        let prefixes: Vec<String> = parsed
            .get("receivers")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|prefix| prefix.starts_with('/'))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let allowed = matches_any(&prefixes);
        let cache_ttl =
            parse_well_known_cache_ttl(response.cache_control.as_deref(), WELL_KNOWN_TTL);
        if let Some(ttl) = cache_ttl {
            let now = Instant::now();
            let mut cache = self.well_known.lock();
            if cache.len() >= MAX_WELL_KNOWN_CACHE {
                cache.retain(|_, (expires_at, _)| *expires_at > now);
                if cache.len() >= MAX_WELL_KNOWN_CACHE
                    && let Some(oldest) = cache
                        .iter()
                        .min_by_key(|(_, (expires_at, _))| *expires_at)
                        .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(origin, (now + ttl, prefixes));
        }
        allowed
    }

    async fn challenge(
        &self,
        url: &Url,
        secret: &[u8],
        subscription_id: &str,
    ) -> Result<(), McpError> {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).expect("the OS random source is unavailable");
        let challenge = base64_url(nonce);
        let envelope = ControlEnvelope::Verification {
            challenge: challenge.clone(),
        };
        let body = serde_json::to_vec(&envelope)
            .map_err(|e| McpError::internal(format!("serialize verification: {e}")))?;
        let headers = delivery_headers(
            secret,
            subscription_id,
            &format!("msg_verification_{}", random_id()),
            &body,
        );
        let response = self
            .send_http(
                url,
                "POST",
                body,
                headers,
                self.config.request_timeout,
                true,
            )
            .await
            .map_err(|reason| errors::callback_endpoint(reason.as_str()))?;
        if !(200..300).contains(&response.status) {
            return Err(errors::callback_endpoint(
                DeliveryFailure::ChallengeFailed.as_str(),
            ));
        }
        let echoed = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|value| {
                value
                    .get("challenge")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let matches = echoed
            .as_deref()
            .is_some_and(|echoed| constant_time_eq(echoed.as_bytes(), challenge.as_bytes()));
        if matches {
            Ok(())
        } else {
            Err(errors::callback_endpoint(
                DeliveryFailure::ChallengeFailed.as_str(),
            ))
        }
    }

    /// Send one signed request using the shared pooled `reqwest::Client`.
    /// Literal IP targets are validated against `is_globally_routable`, and
    /// domain targets are resolved and validated through `WebhookDnsResolver`
    /// before connecting (preventing DNS rebinding). Redirects and environment
    /// proxies are disabled.
    async fn send_http(
        &self,
        url: &Url,
        method: &str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
        timeout: Duration,
        read_body: bool,
    ) -> Result<HttpReply, DeliveryFailure> {
        validate_target_url(url, &self.config)?;
        let mut request = self
            .http_client
            .request(
                reqwest::Method::from_bytes(method.as_bytes())
                    .map_err(|_| DeliveryFailure::Http4xx)?,
                url.clone(),
            )
            .timeout(timeout);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request
            .body(body)
            .send()
            .await
            .map_err(|error| classify_reqwest(&error))?;
        let status = response.status().as_u16();
        let cache_control = response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        if !read_body {
            return Ok(HttpReply {
                status,
                cache_control,
                retry_after,
                body: Vec::new(),
            });
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        use futures::StreamExt as _;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| classify_reqwest(&error))?;
            if bytes.len().saturating_add(chunk.len()) > 64 * 1024 {
                return Err(DeliveryFailure::Http4xx);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(HttpReply {
            status,
            cache_control,
            retry_after,
            body: bytes,
        })
    }
}

struct HttpReply {
    status: u16,
    cache_control: Option<String>,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

/// Parse `Cache-Control` for `well_known_allows`. Returns `None` when caching
/// must be skipped (`no-store`, `no-cache`, or `max-age=0`), otherwise the
/// effective TTL capped at `default_ttl`.
fn parse_well_known_cache_ttl(header: Option<&str>, default_ttl: Duration) -> Option<Duration> {
    let Some(header) = header else {
        return Some(default_ttl);
    };
    let mut ttl = default_ttl;
    for directive in header.split(',') {
        let token = directive.trim();
        if token.eq_ignore_ascii_case("no-store") || token.eq_ignore_ascii_case("no-cache") {
            return None;
        }
        if let Some((name, value)) = token.split_once('=')
            && name.trim().eq_ignore_ascii_case("max-age")
        {
            let cleaned = value.trim().trim_matches('"');
            if let Ok(secs) = cleaned.parse::<u64>() {
                if secs == 0 {
                    return None;
                }
                ttl = ttl.min(Duration::from_secs(secs));
            }
        }
    }
    Some(ttl)
}

async fn run_worker(
    service: Weak<WebhookService>,
    subscription: Arc<WebhookSubscription>,
    mut rx: mpsc::UnboundedReceiver<DeliveryJob>,
) {
    let mut deliveries = JoinSet::new();
    let poll_task = subscription
        .source
        .poll_backed()
        .then(|| tokio::spawn(run_poll_loop(service.clone(), Arc::clone(&subscription))));
    let max_concurrent = service
        .upgrade()
        .map(|service| service.config.max_concurrent_deliveries.max(1))
        .unwrap_or(1);
    let mut terminated: Option<(ControlEnvelope, String)> = None;
    loop {
        tokio::select! {
            _ = subscription.cancel.cancelled() => break,
            job = rx.recv() => {
                let Some(job) = job else { break };
                match job {
                    DeliveryJob::Event(job) => {
                        wait_for_slot(&mut deliveries, max_concurrent, &subscription.cancel).await;
                        if subscription.cancel.is_cancelled() {
                            break;
                        }
                        let service = service.clone();
                        let subscription = Arc::clone(&subscription);
                        deliveries.spawn(async move {
                            deliver_event(service, subscription, job).await;
                        });
                    }
                    DeliveryJob::Control { envelope, id } => {
                        if matches!(envelope, ControlEnvelope::Gap { .. }) {
                            subscription.state.gap_queued.store(false, Ordering::Release);
                        }
                        if matches!(envelope, ControlEnvelope::Terminated { .. }) {
                            // No event may follow a termination envelope. Stop
                            // accepting work, cancel in-flight deliveries, and
                            // send the termination last.
                            terminated = Some((envelope, id));
                            rx.close();
                            break;
                        }
                        wait_for_slot(&mut deliveries, max_concurrent, &subscription.cancel).await;
                        if subscription.cancel.is_cancelled() {
                            break;
                        }
                        let task_service = service.clone();
                        let task_subscription = Arc::clone(&subscription);
                        deliveries.spawn(async move {
                            deliver_control(task_service, task_subscription, envelope, id).await;
                        });
                    }
                }
            }
            Some(_) = deliveries.join_next(), if !deliveries.is_empty() => {}
        }
    }
    if let Some(poll_task) = poll_task {
        poll_task.abort();
    }
    if let Some((envelope, id)) = terminated {
        subscription.cancel.cancel();
        while deliveries.join_next().await.is_some() {}
        deliver_control(service, Arc::clone(&subscription), envelope, id).await;
    } else {
        deliveries.shutdown().await;
    }
}

async fn wait_for_slot(
    deliveries: &mut JoinSet<()>,
    max_concurrent: usize,
    cancel: &CancellationToken,
) {
    while deliveries.len() >= max_concurrent {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = deliveries.join_next() => {}
        }
    }
}

async fn run_poll_loop(service: Weak<WebhookService>, subscription: Arc<WebhookSubscription>) {
    let mut delay = service
        .upgrade()
        .map(|service| service.config.poll_interval)
        .unwrap_or_else(|| Duration::from_secs(1));
    let mut panic_streak: u32 = 0;
    loop {
        tokio::select! {
            _ = subscription.cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        let Some(service) = service.upgrade() else {
            break;
        };
        let cursor = subscription.poll_cursor.lock().clone();
        let sub_ctx = subscription.context_snapshot();
        let protocol_version = sub_ctx.request.protocol_version.clone();
        let request = SourceRequest {
            name: subscription.name.clone(),
            arguments: sub_ctx.arguments,
            cursor,
            max_age_ms: subscription.max_age_ms,
            max_events: None,
            request: sub_ctx.request,
        };
        match catch_panic(subscription.source.poll(request)).await {
            Ok(Ok(batch)) => {
                panic_streak = 0;
                if subscription.source.supports_replay() {
                    if let Some(next) = batch.cursor.clone() {
                        *subscription.poll_cursor.lock() = Some(next);
                    }
                    if batch.truncated {
                        let cursor = subscription.poll_cursor.lock().clone().unwrap_or_default();
                        subscription.send_control(ControlEnvelope::Gap { cursor });
                    }
                }
                for event in batch.events {
                    subscription.enqueue(event, service.config.max_pending_per_subscription);
                }
                delay = Duration::from_millis(batch.next_poll_ms.max(100));
            }
            Ok(Err(error)) => {
                panic_streak = 0;
                let code = error.jsonrpc_code(&protocol_version);
                if matches!(
                    code,
                    turbomcp_core::codes::FORBIDDEN
                        | turbomcp_core::codes::NOT_FOUND
                        | turbomcp_core::codes::UNSUPPORTED
                ) {
                    service
                        .terminate(&subscription.id, errors::wire_error(&error))
                        .await;
                    break;
                }
                delay = service.config.poll_interval;
            }
            Err(panic_msg) => {
                panic_streak = panic_streak.saturating_add(1);
                tracing::error!(
                    panic = %panic_msg,
                    subscription_id = %subscription.id,
                    event = %subscription.name,
                    streak = panic_streak,
                    "webhook source poll panicked; backing off"
                );
                let base = service.config.poll_interval.max(Duration::from_millis(50));
                delay = base
                    .saturating_mul(1u32 << (panic_streak - 1).min(6))
                    .min(service.config.retry.max_backoff.max(base));
            }
        }
    }
}

async fn deliver_event(
    service: Weak<WebhookService>,
    subscription: Arc<WebhookSubscription>,
    job: PendingDelivery,
) {
    let Some(service) = service.upgrade() else {
        return;
    };
    let state = Arc::clone(&subscription.state);
    let retry = service.config.retry.clone();
    let mut started = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let sub_ctx = subscription.context_snapshot();
        match catch_panic(subscription.source.authorize(&sub_ctx)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let error = errors::wire_error(&error);
                service.terminate(&subscription.id, error).await;
                break;
            }
            Err(panic_msg) => {
                tracing::error!(
                    panic = %panic_msg,
                    subscription_id = %subscription.id,
                    event = %subscription.name,
                    "webhook source authorize panicked; terminating subscription"
                );
                let error = errors::wire_error(&McpError::internal("event authorization panicked"));
                service.terminate(&subscription.id, error).await;
                break;
            }
        }
        if state.suspended.load(Ordering::Acquire) {
            let paused = Instant::now();
            if !wait_until_active(&state, &subscription.cancel).await {
                break;
            }
            // Suspension pauses the retry window; it does not consume it.
            started += paused.elapsed();
        }
        if let Some(limiter) = &subscription.outbound_limiter {
            let wait = limiter.lock().reserve();
            if !wait.is_zero() {
                state.set_throttled_until(Instant::now() + wait);
                tokio::select! {
                    _ = subscription.cancel.cancelled() => {
                        state.pending.fetch_sub(1, Ordering::AcqRel);
                        state.watermark.lock().complete(job.seq);
                        return;
                    }
                    _ = tokio::time::sleep(wait) => {}
                }
                state.clear_expired_throttle();
            }
        }
        let secrets = subscription.secrets();
        let body = match serde_json::to_vec(&job.event) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!(%error, "event payload did not serialize");
                break;
            }
        };
        let headers = delivery_headers_multi(&secrets, &subscription.id, &job.webhook_id, &body);
        let result = service
            .send_http(
                &subscription.url,
                "POST",
                body,
                headers,
                service.config.request_timeout,
                false,
            )
            .await;
        let mut retry_after_hint = None;
        let failure = match result {
            Ok(HttpReply {
                status: 200..=299, ..
            }) => {
                state.record_success();
                state.watermark.lock().complete(job.seq);
                state.pending.fetch_sub(1, Ordering::AcqRel);
                return;
            }
            // The receiver refuses this delivery and does not want it
            // retried; the subscription itself stays active.
            Ok(HttpReply {
                status: 413 | 410, ..
            }) => break,
            Ok(HttpReply {
                status: 429,
                retry_after,
                ..
            }) => {
                retry_after_hint = retry_after;
                Some(DeliveryFailure::Http4xx)
            }
            Ok(HttpReply {
                status: 400..=499, ..
            }) => Some(DeliveryFailure::Http4xx),
            Ok(_) => Some(DeliveryFailure::Http5xx),
            Err(failure) => Some(failure),
        };
        let suspended = state.record_failure(failure.expect("a non-success has a category"));
        if suspended {
            continue;
        }
        if attempt >= retry.max_attempts || started.elapsed() >= retry.max_elapsed {
            break;
        }
        let backoff = retry_after_hint
            .map(|hint| hint.min(retry.max_backoff))
            .unwrap_or_else(|| {
                retry
                    .initial_backoff
                    .saturating_mul(1u32 << (attempt - 1).min(16))
                    .min(retry.max_backoff)
            });
        if retry_after_hint.is_some() {
            state.set_throttled_until(Instant::now() + backoff);
        }
        tokio::select! {
            _ = subscription.cancel.cancelled() => {
                state.pending.fetch_sub(1, Ordering::AcqRel);
                state.watermark.lock().complete(job.seq);
                return;
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        state.clear_expired_throttle();
    }
    state.pending.fetch_sub(1, Ordering::AcqRel);
    state.watermark.lock().complete(job.seq);
}

/// Wait until delivery is reactivated, without losing a wakeup that races
/// the state check. Returns `false` when the subscription is cancelled.
async fn wait_until_active(state: &DeliveryState, cancel: &CancellationToken) -> bool {
    loop {
        if !state.suspended.load(Ordering::Acquire) {
            return true;
        }
        let notified = state.resume.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !state.suspended.load(Ordering::Acquire) {
            return true;
        }
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = notified => {}
        }
    }
}

async fn deliver_control(
    service: Weak<WebhookService>,
    subscription: Arc<WebhookSubscription>,
    envelope: ControlEnvelope,
    webhook_id: String,
) {
    let Some(service) = service.upgrade() else {
        return;
    };
    let body = match serde_json::to_vec(&envelope) {
        Ok(body) => body,
        Err(_) => return,
    };
    let retry = service.config.retry.clone();
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let secrets = subscription.secrets();
        let headers = delivery_headers_multi(&secrets, &subscription.id, &webhook_id, &body);
        let result = service
            .send_http(
                &subscription.url,
                "POST",
                body.clone(),
                headers,
                service.config.request_timeout,
                false,
            )
            .await;
        match result {
            Ok(HttpReply {
                status: 200..=299, ..
            }) => return,
            Ok(HttpReply {
                status: 413 | 410, ..
            }) => return,
            Ok(_) | Err(_) => {}
        }
        if attempt >= retry.max_attempts || started.elapsed() >= retry.max_elapsed {
            return;
        }
        let backoff = retry
            .initial_backoff
            .saturating_mul(1u32 << (attempt - 1).min(16))
            .min(retry.max_backoff);
        if matches!(envelope, ControlEnvelope::Terminated { .. }) {
            tokio::time::sleep(backoff).await;
        } else {
            tokio::select! {
                _ = subscription.cancel.cancelled() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
        }
    }
}

fn delivery_headers(
    secret: &[u8],
    subscription_id: &str,
    webhook_id: &str,
    body: &[u8],
) -> Vec<(String, String)> {
    delivery_headers_multi(
        &[Zeroizing::new(secret.to_vec())],
        subscription_id,
        webhook_id,
        body,
    )
}

fn delivery_headers_multi(
    secrets: &[Zeroizing<Vec<u8>>],
    subscription_id: &str,
    webhook_id: &str,
    body: &[u8],
) -> Vec<(String, String)> {
    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
    let signatures = secrets
        .iter()
        .map(|secret| signature::sign(secret, webhook_id, timestamp, body))
        .collect::<Vec<_>>()
        .join(" ");
    vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        (WEBHOOK_ID.to_owned(), webhook_id.to_owned()),
        (WEBHOOK_TIMESTAMP.to_owned(), timestamp.to_string()),
        (WEBHOOK_SIGNATURE.to_owned(), signatures),
        (SUBSCRIPTION_ID.to_owned(), subscription_id.to_owned()),
    ]
}

pub(crate) fn parse_callback_url(raw: &str, config: &WebhookConfig) -> Result<Url, McpError> {
    let url = Url::parse(raw).map_err(|error| {
        McpError::invalid_params(format!("invalid webhook delivery.url: {error}"))
    })?;
    let scheme_ok =
        url.scheme() == "https" || (config.insecure_allow_http && url.scheme() == "http");
    if !scheme_ok {
        return Err(McpError::invalid_params(
            "webhook delivery.url must use https://",
        ));
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(McpError::invalid_params(
            "webhook delivery.url must be an HTTPS URL with a host and no userinfo",
        ));
    }
    if url.fragment().is_some() {
        return Err(McpError::invalid_params(
            "webhook delivery.url must not carry a fragment",
        ));
    }
    Ok(url)
}

pub(crate) fn subscription_id(
    principal: &str,
    url: &Url,
    name: &str,
    arguments: &Arguments,
) -> String {
    let tuple = json!([principal, url.as_str(), name, arguments_value(arguments)]);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(canonical(&tuple));
    let mut id = String::from("sub_");
    for byte in &digest[..16] {
        use core::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    id
}

fn random_id() -> String {
    let mut bytes = [0u8; 18];
    getrandom::fill(&mut bytes).expect("the OS random source is unavailable");
    base64_url(bytes)
}

fn base64_url(bytes: impl AsRef<[u8]>) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    a.ct_eq(b).into()
}

fn url_matches_prefix(url: &Url, prefix: &str) -> bool {
    let raw = url.as_str();
    let Some(rest) = raw.strip_prefix(prefix) else {
        return false;
    };
    // Enforce authority and path-segment boundaries so neither
    // `https://trusted.example` matches `https://trusted.example.evil.com/...`
    // nor `https://trusted.example/hooks` matches
    // `https://trusted.example/hooks-admin/...`.
    if !prefix.ends_with('/') {
        return rest.is_empty()
            || rest.starts_with('/')
            || rest.starts_with('?')
            || rest.starts_with('#');
    }
    true
}

fn refresh_deadline(ttl: Duration) -> Option<String> {
    let millis = i64::try_from(ttl.as_millis()).ok()?;
    let deadline =
        time::OffsetDateTime::now_utc().checked_add(time::Duration::milliseconds(millis))?;
    deadline
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn classify_reqwest(error: &reqwest::Error) -> DeliveryFailure {
    if error.is_timeout() {
        DeliveryFailure::Timeout
    } else if error.is_connect() {
        let text = error.to_string().to_ascii_lowercase();
        if text.contains("certificate") || text.contains("tls") || text.contains("ssl") {
            DeliveryFailure::Tls
        } else {
            DeliveryFailure::ConnectionRefused
        }
    } else if error.is_request() {
        DeliveryFailure::Tls
    } else {
        DeliveryFailure::Http5xx
    }
}

fn validate_target_url(url: &Url, config: &WebhookConfig) -> Result<(), DeliveryFailure> {
    if url.scheme() != "https" && !(config.insecure_allow_http && url.scheme() == "http") {
        return Err(DeliveryFailure::Tls);
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if !config.insecure_allow_private_networks && !is_globally_routable(IpAddr::V4(ip)) {
                return Err(DeliveryFailure::ConnectionRefused);
            }
            Ok(())
        }
        Some(Host::Ipv6(ip)) => {
            if !config.insecure_allow_private_networks && !is_globally_routable(IpAddr::V6(ip)) {
                return Err(DeliveryFailure::ConnectionRefused);
            }
            Ok(())
        }
        Some(Host::Domain(_)) => Ok(()),
        None => Err(DeliveryFailure::ConnectionRefused),
    }
}

/// Whether `ip` is globally routable for SSRF purposes. This is deliberately
/// conservative: only global IPv4 unicast (minus special-purpose ranges) and
/// IPv6 global unicast `2000::/3` (minus transition/documentation ranges) are
/// accepted.
fn is_globally_routable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ipv4_global(ip),
        IpAddr::V6(ip) => ipv6_global(ip),
    }
}

fn ipv4_global(ip: Ipv4Addr) -> bool {
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
    {
        return false;
    }
    let [a, b, _, _] = ip.octets();
    // 0/8, 100.64/10 (shared), 192.0.0/24 (IETF), 192.88.99/24 (6to4
    // relay), 198.18/15 (benchmark), 240/4 (reserved).
    !(a == 0
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0)
        || (a == 192 && b == 88)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn ipv6_global(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    if segments[0] & 0xe000 != 0x2000 {
        return false;
    }
    // Documentation, benchmarking, ORCHID, 6to4, Teredo, and the
    // discard-only prefix are not safe callback destinations.
    if (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || (segments[0] == 0x2001 && segments[1] == 0x0002)
        || (segments[0] == 0x2001 && (0x0010..=0x001f).contains(&segments[1]))
        || (segments[0] == 0x2001 && (0x0020..=0x002f).contains(&segments[1]))
        || segments[0] == 0x2002
        || (segments[0] == 0x2001 && segments[1] == 0x0000)
        || (segments[0] == 0x3fff && segments[1] < 0x1000)
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::EventsExtension;
    use crate::server::hooks::{EventHooks, HooksOnly, PollBatch};
    use crate::wire::{EventOccurrence, EventType, PollParams, SubscribeParams, WebhookDelivery};
    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use turbomcp_core::{Identity, McpError};

    fn event(name: &str) -> EventType {
        EventType::new(
            name,
            "test",
            json!({"type": "object"}),
            json!({"type": "object"}),
        )
    }

    fn authenticated_context(principal: &str) -> RequestContext {
        let mut context = RequestContext::default();
        context.identity = Identity::bearer(principal, Arguments::new());
        context
    }

    fn extension_subscribe_params(url: &Url) -> SubscribeParams {
        SubscribeParams {
            name: "x".to_owned(),
            arguments: Arguments::new(),
            delivery: WebhookDelivery {
                mode: "webhook".to_owned(),
                url: url.as_str().to_owned(),
                secret: crate::signature::generate_secret(),
            },
            cursor: None,
            max_age_ms: None,
            ttl_ms: None,
        }
    }

    fn prepared_for<'a>(
        url: &Url,
        secret: Vec<u8>,
        context: &'a RequestContext,
        ttl_ms: Option<Option<u64>>,
    ) -> PreparedSubscribe<'a> {
        PreparedSubscribe {
            source: Arc::new(NoopSource),
            name: "x",
            arguments: Arguments::new(),
            context,
            url: url.clone(),
            secret: Zeroizing::new(secret),
            ttl_ms,
            max_age_ms: None,
            initial_cursor: None,
            resume_cursor: None,
            initial_events: Vec::new(),
            truncated: false,
            ring_replay: None,
            pre_authorized: false,
        }
    }

    #[derive(Debug)]
    struct NoopSource;

    #[async_trait]
    impl EventHooks for NoopSource {}

    #[async_trait]
    impl EventSource for NoopSource {
        async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
            Ok(PollBatch::empty(None, 3_600_000))
        }

        fn poll_backed(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct ShapingHooks;

    #[async_trait]
    impl EventHooks for ShapingHooks {
        async fn matches(
            &self,
            _subscription: &SubscriptionContext,
            event: &EventOccurrence,
        ) -> bool {
            event.data.get("keep").and_then(Value::as_bool) != Some(false)
        }

        async fn transform(
            &self,
            _subscription: &SubscriptionContext,
            event: &EventOccurrence,
        ) -> Result<Option<EventOccurrence>, McpError> {
            if event.data.get("drop").and_then(Value::as_bool) == Some(true) {
                return Ok(None);
            }
            let mut event = event.clone();
            event.data["shaped"] = json!(true);
            Ok(Some(event))
        }
    }

    struct Captured {
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn spawn_receiver(
        status: u16,
    ) -> (Url, mpsc::UnboundedReceiver<Captured>, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let count = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&count);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = tx.clone();
                let accepted = Arc::clone(&accepted);
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut start = None;
                    while start.is_none() {
                        let read = socket.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        start = buffer
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|position| position + 4);
                    }
                    let start = start.unwrap();
                    let mut headers = HashMap::new();
                    for line in String::from_utf8_lossy(&buffer[..start]).lines().skip(1) {
                        if let Some((name, value)) = line.split_once(':') {
                            headers
                                .insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                        }
                    }
                    let length = headers
                        .get("content-length")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buffer.len() < start + length {
                        let read = socket.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let end = (start + length).min(buffer.len());
                    accepted.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.send(Captured {
                        headers,
                        body: buffer[start..end].to_vec(),
                    });
                    let reason = match status {
                        200 => "OK",
                        410 => "Gone",
                        413 => "Payload Too Large",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (
            Url::parse(&format!("http://{address}/hook")).unwrap(),
            rx,
            count,
        )
    }

    async fn spawn_challenge_receiver() -> (Url, mpsc::UnboundedReceiver<Captured>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let start = loop {
                        let read = socket.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if let Some(start) = buffer
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .map(|position| position + 4)
                        {
                            break start;
                        }
                    };
                    let mut headers = HashMap::new();
                    for line in String::from_utf8_lossy(&buffer[..start]).lines().skip(1) {
                        if let Some((name, value)) = line.split_once(':') {
                            headers
                                .insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                        }
                    }
                    let length = headers
                        .get("content-length")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    while buffer.len() < start + length {
                        let read = socket.read(&mut chunk).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                    let end = (start + length).min(buffer.len());
                    let body = buffer[start..end].to_vec();
                    let challenge = serde_json::from_slice::<Value>(&body)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("challenge")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    let response_body = json!({ "challenge": challenge }).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        response_body.len(),
                        response_body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = tx.send(Captured { headers, body });
                });
            }
        });
        (Url::parse(&format!("http://{address}/hook")).unwrap(), rx)
    }

    async fn test_service(
        url: &Url,
        secret: &str,
    ) -> (Arc<WebhookService>, String, Arc<WebhookSubscription>) {
        let mut config = WebhookConfig::new().insecure_for_tests();
        config.poll_interval = Duration::from_secs(3600);
        config.retry = WebhookRetry {
            max_attempts: 3,
            max_elapsed: Duration::from_secs(5),
            initial_backoff: Duration::from_millis(25),
            max_backoff: Duration::from_millis(50),
        };
        let service = Arc::new(WebhookService::new(
            config,
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let mut context = RequestContext::default();
        context.identity = Identity::bearer("alice", Arguments::new());
        let result = service
            .subscribe(PreparedSubscribe {
                source: Arc::new(NoopSource),
                name: "x",
                arguments: Arguments::new(),
                context: &context,
                url: url.clone(),
                secret: Zeroizing::new(crate::signature::decode_secret(secret).unwrap()),
                ttl_ms: None,
                max_age_ms: None,
                initial_cursor: Some("cursor-0".to_owned()),
                resume_cursor: Some("cursor-0".to_owned()),
                initial_events: Vec::new(),
                truncated: false,
                ring_replay: None,
                pre_authorized: false,
            })
            .await
            .unwrap();
        let subscription = service.get(&result.id).unwrap();
        (service, result.id, subscription)
    }

    fn occurrence(id: &str, cursor: &str) -> EventOccurrence {
        EventOccurrence {
            event_id: id.to_owned(),
            name: "x".to_owned(),
            timestamp: now_rfc3339(),
            data: json!({}),
            cursor: Some(cursor.to_owned()),
            meta: None,
        }
    }

    #[test]
    fn ssrf_ranges_are_blocked() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "198.18.0.1",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(!is_globally_routable(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "93.184.216.34"] {
            assert!(is_globally_routable(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["::1", "fe80::1", "fc00::1", "2001:db8::1", "2002::1"] {
            assert!(!is_globally_routable(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_globally_routable(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }

    #[test]
    fn watermark_advances_only_over_completed_prefixes() {
        let mut watermark = Watermark::default();
        let (first, safe) = watermark.enqueue(Some("a".into()));
        assert_eq!(safe, None);
        let (second, safe) = watermark.enqueue(Some("b".into()));
        assert_eq!(safe, None);
        watermark.complete(second);
        assert_eq!(watermark.current, None, "a hole still blocks the watermark");
        watermark.complete(first);
        assert_eq!(watermark.current.as_deref(), Some("b"));
    }

    #[test]
    fn overload_queues_only_the_first_missing_position() {
        let state = DeliveryState::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        for position in 0..1000 {
            state.enqueue_gap(&tx, || position.to_string());
        }
        assert!(matches!(rx.try_recv(), Ok(DeliveryJob::Control {
            envelope: ControlEnvelope::Gap { cursor }, ..
        }) if cursor == "0"));
        assert!(rx.is_empty());
    }

    #[test]
    fn subscription_ids_are_scoped_by_principal_and_arguments() {
        let url = Url::parse("https://example.com/hook").unwrap();
        let a = subscription_id("alice", &url, "x", &Arguments::new());
        let b = subscription_id("bob", &url, "x", &Arguments::new());
        let mut args = Arguments::new();
        args.insert("channel".into(), json!("a"));
        let c = subscription_id("alice", &url, "x", &args);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, subscription_id("alice", &url, "x", &Arguments::new()));
    }

    #[tokio::test]
    async fn webhook_delivery_is_signed_and_uses_safe_watermarks() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let secret = crate::signature::generate_secret();
        let secret_bytes = crate::signature::decode_secret(&secret).unwrap();
        let (_service, _id, subscription) = test_service(&url, &secret).await;

        subscription.enqueue(occurrence("e1", "cursor-1"), 100);
        let first = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&first.body).unwrap();
        assert_eq!(body["eventId"], "e1");
        assert_eq!(body["cursor"], "cursor-0");
        let timestamp = first.headers["webhook-timestamp"].parse::<i64>().unwrap();
        assert!(crate::signature::verify(
            &secret_bytes,
            &first.headers["webhook-id"],
            timestamp,
            &first.body,
            &first.headers["webhook-signature"],
            timestamp,
            300,
        ));

        for _ in 0..100 {
            if subscription.state.watermark.lock().current.as_deref() == Some("cursor-1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        subscription.enqueue(occurrence("e2", "cursor-2"), 100);
        let second = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&second.body).unwrap();
        assert_eq!(body["eventId"], "e2");
        assert_eq!(body["cursor"], "cursor-1");
    }

    #[tokio::test]
    async fn emit_only_replay_separates_the_response_watermark_from_poll_resume() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let extension = EventsExtension::builder()
            .event(event("x"))
            .with_webhook(WebhookConfig::new().insecure_for_tests())
            .build()
            .unwrap();
        let context = authenticated_context("alice");
        let bootstrap = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap()
            .cursor;
        extension
            .emit(EventOccurrence::now("x", json!({"n": 1})).with_event_id("e1"))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"n": 2})).with_event_id("e2"))
            .await
            .unwrap();

        let mut params = extension_subscribe_params(&url);
        params.cursor = bootstrap.clone();
        let result: SubscribeResult =
            serde_json::from_value(extension.subscribe(params, &context).await.unwrap()).unwrap();
        assert_eq!(result.cursor, bootstrap);

        let subscription = extension
            .inner
            .webhooks
            .as_ref()
            .unwrap()
            .get(&result.id)
            .unwrap();
        let resume = subscription.poll_cursor.lock().clone();
        assert!(resume.is_some());
        assert_ne!(resume, result.cursor);

        let first = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&first.body).unwrap();
        assert_eq!(body["eventId"], "e1");
        assert_eq!(body["cursor"].as_str(), result.cursor.as_deref());
    }

    #[tokio::test]
    async fn emit_only_replay_applies_subscription_hooks() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let source = Arc::new(HooksOnly(ShapingHooks));
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .with_webhook(WebhookConfig::new().insecure_for_tests())
            .build()
            .unwrap();
        let context = authenticated_context("alice");
        let bootstrap = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap()
            .cursor;
        extension
            .emit(EventOccurrence::now("x", json!({"keep": true})).with_event_id("keep"))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"keep": false})).with_event_id("filtered"))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"drop": true})).with_event_id("dropped"))
            .await
            .unwrap();

        let mut params = extension_subscribe_params(&url);
        params.cursor = bootstrap;
        let result: SubscribeResult =
            serde_json::from_value(extension.subscribe(params, &context).await.unwrap()).unwrap();
        assert!(!result.id.is_empty());

        let captured = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .expect("replay delivery")
            .expect("receiver open");
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(body["eventId"], "keep");
        assert_eq!(body["data"]["shaped"], json!(true));
        assert!(
            tokio::time::timeout(Duration::from_millis(300), delivered.recv())
                .await
                .is_err(),
            "filtered and dropped replay events must not be delivered"
        );
    }

    #[tokio::test]
    async fn webhook_verification_challenge_is_signed_and_echoed_end_to_end() {
        let (url, mut captured) = spawn_challenge_receiver().await;
        let mut config = WebhookConfig::new();
        config.insecure_allow_http = true;
        config.insecure_allow_private_networks = true;
        config.verify_well_known = false;
        config.request_timeout = Duration::from_secs(2);
        let extension = EventsExtension::builder()
            .event(event("x"))
            .with_webhook(config)
            .build()
            .unwrap();
        let context = authenticated_context("alice");
        let mut params = extension_subscribe_params(&url);
        let secret = crate::signature::decode_secret(&params.delivery.secret).unwrap();
        params.cursor = None;

        let result: SubscribeResult =
            serde_json::from_value(extension.subscribe(params, &context).await.unwrap()).unwrap();
        assert!(!result.id.is_empty());

        let request = tokio::time::timeout(Duration::from_secs(2), captured.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["type"], "verification");
        assert!(
            body["challenge"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        let timestamp = request.headers["webhook-timestamp"].parse::<i64>().unwrap();
        assert!(
            crate::signature::verify(
                &secret,
                &request.headers["webhook-id"],
                timestamp,
                &request.body,
                &request.headers["webhook-signature"],
                timestamp,
                300,
            ),
            "verification challenge must be signed with the subscription secret"
        );
        assert_eq!(
            request.headers["x-mcp-subscription-id"], result.id,
            "the challenge binds the URL to the server-derived subscription id"
        );
    }

    #[tokio::test]
    async fn webhook_413_and_410_are_not_retried() {
        for status in [410, 413] {
            let (url, mut delivered, count) = spawn_receiver(status).await;
            let secret = crate::signature::generate_secret();
            let (_service, _id, subscription) = test_service(&url, &secret).await;
            subscription.enqueue(occurrence("e1", "cursor-1"), 100);
            let _ = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(count.load(Ordering::SeqCst), 1, "status {status}");
        }
    }

    #[tokio::test]
    async fn webhook_5xx_is_retried() {
        let (url, mut delivered, count) = spawn_receiver(500).await;
        let secret = crate::signature::generate_secret();
        let (_service, _id, subscription) = test_service(&url, &secret).await;
        subscription.enqueue(occurrence("e1", "cursor-1"), 100);
        let _ = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        for _ in 0..100 {
            if count.load(Ordering::SeqCst) >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(count.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn refresh_dual_signs_with_the_previous_secret() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let old = crate::signature::generate_secret();
        let old_bytes = crate::signature::decode_secret(&old).unwrap();
        let (_service, _id, subscription) = test_service(&url, &old).await;
        let new_bytes =
            crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();
        subscription.rotate_secret(Zeroizing::new(new_bytes.clone()));

        subscription.enqueue(occurrence("e1", "cursor-1"), 100);
        let captured = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        let signatures = captured.headers["webhook-signature"].clone();
        assert_eq!(signatures.split_whitespace().count(), 2);
        let timestamp = captured.headers["webhook-timestamp"]
            .parse::<i64>()
            .unwrap();
        assert!(crate::signature::verify_any(
            &[old_bytes, new_bytes],
            &captured.headers["webhook-id"],
            timestamp,
            &captured.body,
            &signatures,
            timestamp,
            300,
        ));
    }

    #[tokio::test]
    async fn refresh_reports_the_pre_refresh_delivery_status() {
        let (url, _delivered, _) = spawn_receiver(200).await;
        let secret = crate::signature::generate_secret();
        let (service, id, subscription) = test_service(&url, &secret).await;
        subscription.state.active.store(false, Ordering::Release);
        *subscription.state.failed_since.lock() = Some(now_rfc3339());
        let context = authenticated_context("alice");
        let new_secret =
            crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();

        let result = service
            .subscribe(prepared_for(&url, new_secret, &context, Some(Some(60_000))))
            .await
            .unwrap();

        assert_eq!(result.id, id);
        assert!(result.refresh_before.is_some());
        let status = result.delivery_status.unwrap();
        assert!(!status.active);
        assert!(status.failed_since.is_some());
        let current = service.get(&id).unwrap();
        assert!(current.state.active.load(Ordering::Acquire));
        assert!(current.state.failed_since.lock().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn webhook_ttl_expiry_removes_the_subscription() {
        let (url, _delivered, _) = spawn_receiver(200).await;
        let service = Arc::new(WebhookService::with_limits(
            WebhookConfig::new().insecure_for_tests(),
            WebhookLimits::new().with_min_ttl(Duration::from_millis(10)),
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let context = authenticated_context("alice");
        let secret = crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();

        let result = service
            .subscribe(prepared_for(&url, secret, &context, Some(Some(50))))
            .await
            .unwrap();
        assert!(service.get(&result.id).is_some());

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(service.get(&result.id).is_none());
    }

    #[tokio::test]
    async fn webhook_limits_are_isolated_per_principal() {
        let mut config = WebhookConfig::new().insecure_for_tests();
        config.max_subscriptions = 10;
        config.max_subscriptions_per_principal = 1;
        let service = Arc::new(WebhookService::new(
            config,
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let alice = authenticated_context("alice");
        let bob = authenticated_context("bob");
        let url = Url::parse("https://example.com/hook").unwrap();
        let other_url = Url::parse("https://example.com/other").unwrap();
        let secret =
            || crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();

        service
            .subscribe(prepared_for(&url, secret(), &alice, None))
            .await
            .unwrap();
        let error = service
            .subscribe(prepared_for(&other_url, secret(), &alice, None))
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::RESOURCE_EXHAUSTED
        );
        service
            .subscribe(prepared_for(&url, secret(), &bob, None))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn termination_is_delivered_after_inflight_events() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let secret = crate::signature::generate_secret();
        let (service, id, subscription) = test_service(&url, &secret).await;
        subscription.enqueue(occurrence("e1", "cursor-1"), 100);
        service
            .terminate(
                &id,
                crate::errors::wire_error(&crate::errors::forbidden("revoked")),
            )
            .await;

        let mut terminated = false;
        for _ in 0..10 {
            let Some(captured) = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
                .await
                .unwrap()
            else {
                break;
            };
            let body: Value = serde_json::from_slice(&captured.body).unwrap();
            if body.get("type").and_then(Value::as_str) == Some("terminated") {
                terminated = true;
                break;
            }
        }
        assert!(terminated);
    }

    #[test]
    fn authority_only_allow_prefix_does_not_match_lookalike_hosts() {
        let prefix = "https://trusted.example";
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example/hooks").unwrap(),
            prefix
        ));
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example").unwrap(),
            prefix
        ));
        assert!(!url_matches_prefix(
            &Url::parse("https://trusted.example.evil.com/hooks").unwrap(),
            prefix
        ));
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example/hooks/v2").unwrap(),
            "https://trusted.example/hooks"
        ));
    }

    #[test]
    fn refresh_deadline_handles_extreme_ttl_without_overflow() {
        assert!(refresh_deadline(Duration::MAX).is_none());
        assert!(refresh_deadline(Duration::from_secs(60)).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn stale_expiry_timer_does_not_remove_resubscribed_entry() {
        let (url, _delivered, _) = spawn_receiver(200).await;
        let service = Arc::new(WebhookService::with_limits(
            WebhookConfig::new().insecure_for_tests(),
            WebhookLimits::new().with_min_ttl(Duration::from_millis(10)),
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let context = authenticated_context("alice");
        let secret =
            || crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();

        let first = service
            .subscribe(prepared_for(&url, secret(), &context, Some(Some(50))))
            .await
            .unwrap();
        service
            .unsubscribe(
                &context,
                UnsubscribeParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    delivery: crate::wire::UnsubscribeDelivery {
                        url: url.as_str().to_owned(),
                    },
                },
            )
            .await
            .unwrap();
        let second = service
            .subscribe(prepared_for(&url, secret(), &context, Some(Some(5_000))))
            .await
            .unwrap();
        assert_eq!(first.id, second.id);

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(
            service.get(&second.id).is_some(),
            "expired timer for the previous subscription must not drop the new one"
        );
    }

    #[test]
    fn url_matches_prefix_enforces_path_segment_boundaries() {
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example/hooks").unwrap(),
            "https://trusted.example/hooks"
        ));
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example/hooks/v2").unwrap(),
            "https://trusted.example/hooks"
        ));
        assert!(url_matches_prefix(
            &Url::parse("https://trusted.example/hooks?a=1").unwrap(),
            "https://trusted.example/hooks"
        ));
        assert!(!url_matches_prefix(
            &Url::parse("https://trusted.example/hooks-admin").unwrap(),
            "https://trusted.example/hooks"
        ));
        assert!(!url_matches_prefix(
            &Url::parse("https://trusted.example/hooks2/v1").unwrap(),
            "https://trusted.example/hooks"
        ));
    }

    #[test]
    fn grant_ttl_enforces_min_ttl_floor_and_refuses_no_expiry() {
        #[allow(deprecated)]
        let config = WebhookConfig::new().allow_no_expiry(true);
        let service = WebhookService::new(config, Arc::new(tokio::sync::Mutex::new(())));
        // Zero and sub-second requests clamp up to `min_ttl` (30s default).
        assert_eq!(
            service.grant_ttl(Some(Some(0))),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            service.grant_ttl(Some(Some(1))),
            Some(Duration::from_secs(30))
        );
        // `ttlMs: null` cannot grant no-expiry on in-memory storage.
        assert_eq!(
            service.grant_ttl(Some(None)),
            Some(Duration::from_secs(5 * 60))
        );
        // Sub-second refresh deadline preserves millisecond precision.
        let before = time::OffsetDateTime::now_utc();
        let deadline_str = refresh_deadline(Duration::from_millis(500)).unwrap();
        let parsed = time::OffsetDateTime::parse(
            &deadline_str,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert!(parsed > before);
    }

    #[tokio::test]
    async fn refresh_updates_stored_request_context_and_terminates_on_revoked_authz() {
        let (url, mut delivered, _) = spawn_receiver(200).await;

        #[derive(Debug)]
        struct ClaimCheckHooks {
            seen_tokens: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl EventHooks for ClaimCheckHooks {
            async fn authorize(&self, subscription: &SubscriptionContext) -> Result<(), McpError> {
                let role = subscription
                    .request
                    .identity
                    .claim("role")
                    .and_then(Value::as_str)
                    .unwrap_or("none")
                    .to_owned();
                self.seen_tokens.lock().push(role.clone());
                if role == "revoked" {
                    return Err(errors::forbidden("role revoked"));
                }
                Ok(())
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let ext = EventsExtension::builder()
            .event_source(
                event("x"),
                Arc::new(HooksOnly(ClaimCheckHooks {
                    seen_tokens: Arc::clone(&seen),
                })),
            )
            .with_webhook(WebhookConfig::new().insecure_for_tests())
            .build()
            .unwrap();

        let ctx_with_role = |role: &str| {
            let mut claims = Arguments::new();
            claims.insert("role".to_owned(), json!(role));
            let mut ctx = RequestContext::default();
            ctx.identity = Identity::bearer("alice", claims);
            ctx
        };

        let params = extension_subscribe_params(&url);
        let first: SubscribeResult = serde_json::from_value(
            ext.subscribe(params.clone(), &ctx_with_role("v1"))
                .await
                .unwrap(),
        )
        .unwrap();

        // Refresh with updated claims (`v2`): stored RequestContext must update.
        ext.subscribe(params.clone(), &ctx_with_role("v2"))
            .await
            .unwrap();
        seen.lock().clear();
        ext.emit(EventOccurrence::now("x", json!({ "ok": true })).with_event_id("e1"))
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            seen.lock().iter().all(|role| role == "v2"),
            "deliveries after refresh must authorize with refreshed claims: {:?}",
            *seen.lock()
        );

        // Refresh with revoked claims: must return Forbidden and terminate existing sub.
        let err = ext
            .subscribe(params, &ctx_with_role("revoked"))
            .await
            .unwrap_err();
        assert_eq!(
            err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::FORBIDDEN
        );
        assert!(
            ext.inner
                .webhooks
                .as_ref()
                .unwrap()
                .get(&first.id)
                .is_none(),
            "failed refresh authorization must terminate the existing subscription"
        );
    }

    #[tokio::test]
    async fn webhook_transform_error_is_transient_and_keeps_subscription_alive() {
        let (url, mut delivered, _) = spawn_receiver(200).await;

        #[derive(Debug)]
        struct TransientTransformHooks;

        #[async_trait]
        impl EventHooks for TransientTransformHooks {
            async fn transform(
                &self,
                _subscription: &SubscriptionContext,
                event: &EventOccurrence,
            ) -> Result<Option<EventOccurrence>, McpError> {
                if event.data.get("bad").and_then(Value::as_bool) == Some(true) {
                    return Err(McpError::internal("transient transform error"));
                }
                Ok(Some(event.clone()))
            }
        }

        let ext = EventsExtension::builder()
            .event_source(event("x"), Arc::new(HooksOnly(TransientTransformHooks)))
            .with_webhook(WebhookConfig::new().insecure_for_tests())
            .build()
            .unwrap();
        let ctx = authenticated_context("alice");
        let sub: SubscribeResult = serde_json::from_value(
            ext.subscribe(extension_subscribe_params(&url), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();

        // Failing occurrence is skipped; subscription stays alive for next occurrence.
        ext.emit(EventOccurrence::now("x", json!({ "bad": true })).with_event_id("bad-1"))
            .await
            .unwrap();
        assert!(ext.inner.webhooks.as_ref().unwrap().get(&sub.id).is_some());

        ext.emit(EventOccurrence::now("x", json!({ "bad": false })).with_event_id("good-1"))
            .await
            .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(body["eventId"], "good-1");
    }

    #[tokio::test]
    async fn per_host_verification_rate_limit_blocks_flooding() {
        let (url, _rx, hits) = spawn_receiver(500).await;
        let mut config = WebhookConfig::new();
        config.insecure_allow_http = true;
        config.insecure_allow_private_networks = true;
        config.verify_well_known = false;
        config.request_timeout = Duration::from_secs(2);
        let limits = WebhookLimits::new().with_verification_rate_limit(2, Duration::from_secs(60));
        let service = Arc::new(WebhookService::with_limits(
            config,
            limits,
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let ctx = authenticated_context("alice");
        let secret =
            || crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();

        // First 2 probes consume the burst (and fail challenge with CallbackEndpointError).
        for i in 0..2 {
            let probe_url = Url::parse(&format!("{url}?probe={i}")).unwrap();
            let err = service
                .subscribe(prepared_for(&probe_url, secret(), &ctx, None))
                .await
                .unwrap_err();
            assert_eq!(
                err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
                turbomcp_core::codes::CALLBACK_ENDPOINT_ERROR
            );
        }
        let hits_before = hits.load(Ordering::SeqCst);

        // Third probe to the same (host, port) must be rejected locally with ResourceExhausted.
        let flood_url = Url::parse(&format!("{url}?probe=flood")).unwrap();
        let err = service
            .subscribe(prepared_for(&flood_url, secret(), &ctx, None))
            .await
            .unwrap_err();
        assert_eq!(
            err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::RESOURCE_EXHAUSTED
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            hits_before,
            "rate-limited probe must not issue outbound HTTP traffic"
        );
    }

    async fn spawn_well_known_server(
        status: u16,
        cache_control: &'static str,
        body: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let cc = if cache_control.is_empty() {
                        String::new()
                    } else {
                        format!("cache-control: {cache_control}\r\n")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} Status\r\ncontent-type: application/json\r\n{cc}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn well_known_checks_http_status_path_boundaries_and_cache_control() {
        // 1. Non-2xx status (404) with valid JSON body must NOT be accepted.
        let (origin_404, _) = spawn_well_known_server(404, "", r#"{"receivers":["/hooks"]}"#).await;
        let mut config = WebhookConfig::new();
        config.insecure_allow_http = true;
        config.insecure_allow_private_networks = true;
        let service = WebhookService::new(config.clone(), Arc::new(tokio::sync::Mutex::new(())));
        assert!(
            !service
                .well_known_allows(&Url::parse(&format!("{origin_404}/hooks/a")).unwrap())
                .await
        );

        // 2. 200 OK enforces path-segment boundaries and honors `Cache-Control: no-store`.
        let (origin_ok, hits) =
            spawn_well_known_server(200, "no-store", r#"{"receivers":["/hooks"]}"#).await;
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_ok}/hooks")).unwrap())
                .await
        );
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_ok}/hooks/sub")).unwrap())
                .await
        );
        assert!(
            !service
                .well_known_allows(&Url::parse(&format!("{origin_ok}/hooks-admin")).unwrap())
                .await
        );
        assert!(
            !service
                .well_known_allows(&Url::parse(&format!("{origin_ok}/hooks2")).unwrap())
                .await
        );
        // `no-store` must prevent caching across calls.
        assert_eq!(hits.load(Ordering::SeqCst), 4);

        // 3. `Cache-Control: max-age=60` caches the response across calls.
        let (origin_cached, cached_hits) =
            spawn_well_known_server(200, "public, max-age=60", r#"{"receivers":["/hooks"]}"#).await;
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_cached}/hooks/a")).unwrap())
                .await
        );
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_cached}/hooks/b")).unwrap())
                .await
        );
        assert_eq!(cached_hits.load(Ordering::SeqCst), 1);

        // 4. `Cache-Control: max-age=0` disables caching.
        let (origin_zero, zero_hits) =
            spawn_well_known_server(200, "max-age=0", r#"{"receivers":["/hooks"]}"#).await;
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_zero}/hooks/a")).unwrap())
                .await
        );
        assert!(
            service
                .well_known_allows(&Url::parse(&format!("{origin_zero}/hooks/b")).unwrap())
                .await
        );
        assert_eq!(zero_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unauthorized_subscribe_never_calls_verify_endpoint() {
        let (url, _rx, hits) = spawn_receiver(200).await;

        #[derive(Debug)]
        struct AlwaysDeny;

        #[async_trait]
        impl EventHooks for AlwaysDeny {
            async fn authorize(&self, _subscription: &SubscriptionContext) -> Result<(), McpError> {
                Err(errors::forbidden("no access"))
            }
        }

        let mut config = WebhookConfig::new();
        config.insecure_allow_http = true;
        config.insecure_allow_private_networks = true;
        config.verify_well_known = true;
        let ext = EventsExtension::builder()
            .event_source(event("x"), Arc::new(HooksOnly(AlwaysDeny)))
            .with_webhook(config)
            .build()
            .unwrap();
        let err = ext
            .subscribe(
                extension_subscribe_params(&url),
                &authenticated_context("alice"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::FORBIDDEN
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "unauthorized subscribe must not trigger well-known GET or verification POST"
        );
    }

    #[tokio::test]
    async fn panicking_poll_source_recovers_and_panicking_authorize_terminates_cleanly() {
        let (url, mut delivered, _) = spawn_receiver(200).await;

        #[derive(Debug)]
        struct FlakyPanicPoll {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl EventHooks for FlakyPanicPoll {}

        #[async_trait]
        impl EventSource for FlakyPanicPoll {
            async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    panic!("simulated source poll panic");
                }
                if n == 2 {
                    return Ok(PollBatch {
                        events: vec![
                            EventOccurrence::now("x", json!({ "recovered": true }))
                                .with_event_id("after-panic"),
                        ],
                        cursor: Some("c2".to_owned()),
                        truncated: false,
                        has_more: false,
                        next_poll_ms: 50,
                    });
                }
                Ok(PollBatch::empty(Some("c0".to_owned()), 50))
            }
        }

        let mut config = WebhookConfig::new().insecure_for_tests();
        config.poll_interval = Duration::from_millis(50);
        let ext = EventsExtension::builder()
            .event_source(
                event("x"),
                Arc::new(FlakyPanicPoll {
                    calls: AtomicUsize::new(0),
                }),
            )
            .with_webhook(config)
            .build()
            .unwrap();
        let ctx = authenticated_context("alice");
        ext.subscribe(extension_subscribe_params(&url), &ctx)
            .await
            .unwrap();

        let got = tokio::time::timeout(Duration::from_secs(3), delivered.recv())
            .await
            .expect("poll loop must survive panic and deliver next batch")
            .unwrap();
        let body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(body["eventId"], "after-panic");

        // Now test panicking `authorize()` inside `deliver_event`.
        #[derive(Debug)]
        struct PanicOnDeliverAuthz {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl EventHooks for PanicOnDeliverAuthz {
            async fn authorize(&self, _subscription: &SubscriptionContext) -> Result<(), McpError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n >= 1 {
                    panic!("simulated authorize panic");
                }
                Ok(())
            }
        }

        let service = Arc::new(WebhookService::new(
            WebhookConfig::new().insecure_for_tests(),
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let sub_res = service
            .subscribe(PreparedSubscribe {
                source: Arc::new(HooksOnly(PanicOnDeliverAuthz {
                    calls: AtomicUsize::new(0),
                })),
                name: "x",
                arguments: Arguments::new(),
                context: &ctx,
                url: url.clone(),
                secret: Zeroizing::new(
                    crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap(),
                ),
                ttl_ms: None,
                max_age_ms: None,
                initial_cursor: None,
                resume_cursor: None,
                initial_events: Vec::new(),
                truncated: false,
                ring_replay: None,
                pre_authorized: false,
            })
            .await
            .unwrap();
        let subscription = service.get(&sub_res.id).unwrap();
        subscription.enqueue(occurrence("e-panic", "c1"), 10);

        for _ in 0..100 {
            if service.get(&sub_res.id).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            service.get(&sub_res.id).is_none(),
            "panicking authorize must terminate the subscription cleanly"
        );
    }

    #[tokio::test]
    async fn outbound_rate_limiter_reports_throttled_delivery_status() {
        let (url, mut delivered, _) = spawn_receiver(200).await;
        let config = WebhookConfig::new().insecure_for_tests();
        let limits = WebhookLimits::new().with_max_deliveries_per_second(Some(1));
        let service = Arc::new(WebhookService::with_limits(
            config,
            limits,
            Arc::new(tokio::sync::Mutex::new(())),
        ));
        let ctx = authenticated_context("alice");
        let secret =
            || crate::signature::decode_secret(&crate::signature::generate_secret()).unwrap();
        let sub_res = service
            .subscribe(prepared_for(&url, secret(), &ctx, None))
            .await
            .unwrap();
        let subscription = service.get(&sub_res.id).unwrap();

        // Enqueue two events: first sends immediately, second is rate-limited (~1s).
        subscription.enqueue(occurrence("e1", "c1"), 10);
        subscription.enqueue(occurrence("e2", "c2"), 10);
        let _ = tokio::time::timeout(Duration::from_secs(2), delivered.recv())
            .await
            .unwrap()
            .unwrap();

        let mut saw_throttled = false;
        for _ in 0..40 {
            let status = subscription.state.status();
            if status.throttled == Some(true) && status.retry_after_ms.is_some() {
                saw_throttled = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_throttled,
            "outbound rate limiter must populate DeliveryStatus::{{throttled, retry_after_ms}}"
        );
    }
}
