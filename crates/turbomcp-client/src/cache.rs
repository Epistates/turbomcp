//! The client-side response cache (SEP-2549).
//!
//! Draft (`2026-07-28`) cacheable results — the four `*/list`s and
//! `resources/read` — carry `ttlMs` (a freshness hint in milliseconds) and
//! `cacheScope`. This cache honors them: a result with `ttlMs > 0` is served
//! from memory until it expires, and the `*_list_changed` /
//! `resources/updated` notifications invalidate the affected entries early.
//! A missing or zero `ttlMs` (including every legacy `2025-11-25` result,
//! whose wire has no cache fields) is never stored, so the cache is inert
//! unless the server opts in. It holds about 64 MiB of parsed results, by an
//! estimate including cursor and URI bytes, and keeps none longer than an hour.
//!
//! Scope: this cache is per-[`Client`](crate::Client) connection. On a
//! transport that guarantees one principal for the connection, `"private"`
//! and `"public"` results are both its to hold. On one that can't (an HTTP
//! transport whose bearer source may present different principals' tokens),
//! only `cacheScope: "public"` results are kept: a `"private"` one (the
//! default) is valid only "for the same authorization context".

use std::time::Duration;

/// Configuration for the SEP-2549 client-side response cache.
///
/// Pass to [`ClientBuilder::with_cache_config`](crate::ClientBuilder::with_cache_config).
/// Inert when the `cache` feature is disabled.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheConfig {
    /// Maximum estimated memory held by cached responses, in bytes
    /// (default: 64 MiB).
    pub max_bytes: u64,
    /// Upper bound on any entry's fresh TTL regardless of the server's
    /// `ttlMs` hint (default: 1 hour).
    pub max_ttl: Duration,
    /// When `true`, serve an expired cached response if refreshing from the
    /// server fails with a transient transport, timeout, or HTTP `5xx` error
    /// (default: `false`). Stale responses are never served on `401`/`403`,
    /// JSON-RPC errors, decode failures, or caller cancellation, and their
    /// `ttlMs` is rewritten to `0` so downstream callers do not re-cache them.
    pub serve_stale_on_error: bool,
}

impl CacheConfig {
    /// Default cache byte budget (64 MiB).
    pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
    /// Default maximum TTL cap (1 hour).
    pub const DEFAULT_MAX_TTL: Duration = Duration::from_secs(60 * 60);

    /// Default cache configuration (64 MiB budget, 1 hour TTL cap,
    /// `serve_stale_on_error: false`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the estimated memory budget in bytes.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set the maximum TTL cap applied to server `ttlMs` hints.
    #[must_use]
    pub fn with_max_ttl(mut self, max_ttl: Duration) -> Self {
        self.max_ttl = max_ttl;
        self
    }

    /// Enable or disable serving stale cached entries when a refresh fails
    /// with a transient transport, timeout, or HTTP `5xx` error.
    #[must_use]
    pub fn with_serve_stale_on_error(mut self, enabled: bool) -> Self {
        self.serve_stale_on_error = enabled;
        self
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: Self::DEFAULT_MAX_BYTES,
            max_ttl: Self::DEFAULT_MAX_TTL,
            serve_stale_on_error: false,
        }
    }
}

#[cfg(feature = "cache")]
mod imp {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use serde_json::Value;
    use turbomcp_protocol::methods::{notification, request};

    use super::CacheConfig;

    /// One cached raw result, when it expires, how long it stays fresh, and
    /// its estimated size.
    #[derive(Clone, Debug)]
    struct Entry {
        value: Value,
        ttl: Duration,
        expires_at: Instant,
        weight: u32,
    }

    /// Each entry expires after its own `ttlMs` unless `serve_stale_on_error`
    /// keeps expired entries available for transient failure fallback (still
    /// bounded by the cache's byte budget and explicit invalidation).
    struct PerEntryTtl {
        keep_stale: bool,
    }

    impl moka::Expiry<Key, Entry> for PerEntryTtl {
        fn expire_after_create(&self, _: &Key, entry: &Entry, _: Instant) -> Option<Duration> {
            (!self.keep_stale).then_some(entry.ttl)
        }

        fn expire_after_update(
            &self,
            _: &Key,
            entry: &Entry,
            _: Instant,
            _: Option<Duration>,
        ) -> Option<Duration> {
            (!self.keep_stale).then_some(entry.ttl)
        }
    }

    /// An estimate of the memory a parsed result holds: every value's slot plus
    /// its string and key bytes.
    fn weight(value: &Value) -> u32 {
        let slot = std::mem::size_of::<Value>();
        let mut bytes = 0usize;
        let mut stack = vec![value];
        while let Some(value) = stack.pop() {
            bytes = bytes.saturating_add(slot);
            match value {
                Value::String(text) => bytes = bytes.saturating_add(text.len()),
                Value::Array(items) => stack.extend(items),
                Value::Object(map) => {
                    for (key, value) in map {
                        bytes = bytes.saturating_add(key.len() + slot);
                        stack.push(value);
                    }
                }
                _ => {}
            }
        }
        u32::try_from(bytes).unwrap_or(u32::MAX)
    }

    /// Method + discriminator (pagination cursor for `*/list`, URI for
    /// `resources/read`) → cached entry.
    type Key = (String, Option<String>);

    /// An in-process response cache keyed by method + discriminator. Shared
    /// between the [`Client`](crate::Client) (lookups/stores) and the connection
    /// actor (notification-driven invalidation).
    #[derive(Debug)]
    pub(crate) struct ResponseCache {
        budget: u64,
        max_ttl: Duration,
        serve_stale_on_error: bool,
        entries: moka::sync::Cache<Key, Entry>,
        /// Whether only `cacheScope: "public"` results may be kept (see the
        /// module docs).
        public_only: bool,
        /// Per [`Family`], how many invalidations have occurred, so a
        /// response requested before one isn't stored after it.
        generations: [AtomicU64; 3],
    }

    /// What one notification invalidates.
    #[derive(Clone, Copy)]
    enum Family {
        Tools,
        Prompts,
        /// Lists, templates and reads: `resources/list_changed` drops all three.
        Resources,
    }

    impl Family {
        fn of_method(method: &str) -> Option<Self> {
            match method {
                request::TOOLS_LIST => Some(Self::Tools),
                request::PROMPTS_LIST => Some(Self::Prompts),
                request::RESOURCES_LIST
                | request::RESOURCES_TEMPLATES_LIST
                | request::RESOURCES_READ => Some(Self::Resources),
                _ => None,
            }
        }

        fn of_notification(method: &str) -> Option<Self> {
            match method {
                notification::TOOLS_LIST_CHANGED => Some(Self::Tools),
                notification::PROMPTS_LIST_CHANGED => Some(Self::Prompts),
                notification::RESOURCES_LIST_CHANGED | notification::RESOURCES_UPDATED => {
                    Some(Self::Resources)
                }
                _ => None,
            }
        }
    }

    /// Where a response came from, for [`ResponseCache::store`]: the generation of
    /// its family when it was requested.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Requested(Option<u64>);

    impl ResponseCache {
        /// A cache that keeps only `cacheScope: "public"` results when
        /// `public_only`, using the given [`CacheConfig`].
        pub(crate) fn with_config(public_only: bool, config: CacheConfig) -> Self {
            Self {
                budget: config.max_bytes,
                max_ttl: config.max_ttl,
                serve_stale_on_error: config.serve_stale_on_error,
                entries: moka::sync::Cache::builder()
                    .max_capacity(config.max_bytes)
                    .weigher(|_: &Key, entry: &Entry| entry.weight)
                    .expire_after(PerEntryTtl {
                        keep_stale: config.serve_stale_on_error,
                    })
                    .support_invalidation_closures()
                    .build(),
                public_only,
                generations: Default::default(),
            }
        }

        /// A cache that keeps only `cacheScope: "public"` results when
        /// `public_only`.
        #[cfg(test)]
        pub(crate) fn new(public_only: bool) -> Self {
            Self::with_config(public_only, CacheConfig::default())
        }

        #[cfg(test)]
        fn with_budget(public_only: bool, bytes: u64) -> Self {
            Self::with_config(public_only, CacheConfig::default().with_max_bytes(bytes))
        }

        /// Drop every entry of `method`.
        fn drop_method(&self, method: &'static str) {
            // Only fails when invalidation closures are off; they're on.
            let _ = self
                .entries
                .invalidate_entries_if(move |(m, _), _| m == method);
        }

        /// Evict a single key (e.g. when a response becomes uncacheable or
        /// required MRTR input retries).
        pub(crate) fn invalidate(&self, method: &str, discriminator: Option<&str>) {
            let key = (method.to_owned(), discriminator.map(str::to_owned));
            self.entries.invalidate(&key);
        }

        /// Forget every page of `method`: the server refused one of its cursors
        /// ("clients SHOULD discard cached pages" for a cursor it no longer
        /// honours), so the rest may be from a list that no longer exists.
        pub(crate) fn forget(&self, method: &str) {
            // A concurrent page request also belongs to the old listing.
            if let Some(family) = Family::of_method(method) {
                self.generations[family as usize].fetch_add(1, Ordering::AcqRel);
            }
            let method = method.to_owned();
            let _ = self
                .entries
                .invalidate_entries_if(move |(m, _), _| *m == method);
        }

        /// A fresh cached result for `method` + `discriminator`, if any.
        /// Rewrites `ttlMs` to the remaining freshness window in milliseconds
        /// so downstream proxies cannot inflate TTL across hops.
        pub(crate) fn get(&self, method: &str, discriminator: Option<&str>) -> Option<Value> {
            let key = (method.to_owned(), discriminator.map(str::to_owned));
            let entry = self.entries.get(&key)?;
            let now = Instant::now();
            if now >= entry.expires_at {
                return None;
            }
            let remaining_ms =
                u64::try_from(entry.expires_at.saturating_duration_since(now).as_millis())
                    .unwrap_or(u64::MAX);
            if remaining_ms == 0 {
                return None;
            }
            let mut value = entry.value;
            if let Some(obj) = value.as_object_mut()
                && obj.contains_key("ttlMs")
            {
                obj.insert("ttlMs".into(), Value::from(remaining_ms));
            }
            Some(value)
        }

        /// Return a cached result even if expired, when `serve_stale_on_error`
        /// is enabled. Rewrites `ttlMs` to `0` so downstream callers do not
        /// re-cache a stale fallback response as fresh.
        pub(crate) fn get_stale(&self, method: &str, discriminator: Option<&str>) -> Option<Value> {
            if !self.serve_stale_on_error {
                return None;
            }
            let key = (method.to_owned(), discriminator.map(str::to_owned));
            let entry = self.entries.get(&key)?;
            let mut value = entry.value;
            if let Some(obj) = value.as_object_mut()
                && obj.contains_key("ttlMs")
            {
                obj.insert("ttlMs".into(), Value::from(0u64));
            }
            Some(value)
        }

        /// Note the generation `method`'s family is at, before requesting it.
        pub(crate) fn requesting(&self, method: &str) -> Requested {
            Requested(
                Family::of_method(method)
                    .map(|f| self.generations[f as usize].load(Ordering::Acquire)),
            )
        }

        /// Store a raw result if its `ttlMs` declares it cacheable. Per SEP-2549,
        /// `ttlMs: 0` means immediately stale and a missing `ttlMs` behaves like
        /// `0` — neither is stored and any existing cached entry for the key is
        /// evicted. Nor is one whose family a notification invalidated after it
        /// was `requested`: "the cached response ... should be considered
        /// immediately stale", and storing it late would make it fresh for its
        /// whole `ttlMs`.
        pub(crate) fn store(
            &self,
            method: &str,
            discriminator: Option<&str>,
            value: &Value,
            requested: Requested,
        ) {
            let key = (method.to_owned(), discriminator.map(str::to_owned));
            if let (Some(family), Requested(Some(then))) = (Family::of_method(method), requested)
                && self.generations[family as usize].load(Ordering::Acquire) != then
            {
                return;
            }
            let Some(ttl_ms) = value
                .get("ttlMs")
                .and_then(crate::client::value_as_u64)
                .filter(|ms| *ms > 0)
            else {
                self.entries.invalidate(&key);
                return;
            };
            // `"private"` is the default scope.
            if self.public_only && value.get("cacheScope").and_then(Value::as_str) != Some("public")
            {
                self.entries.invalidate(&key);
                return;
            }
            // A cursor or URI can dwarf its result. Charge both, and skip
            // cloning a result that already exceeds the entire cache budget.
            let key_bytes = method
                .len()
                .saturating_add(discriminator.map_or(0, str::len));
            let weight = u32::try_from(key_bytes)
                .unwrap_or(u32::MAX)
                .saturating_add(weight(value));
            if u64::from(weight) > self.budget {
                self.entries.invalidate(&key);
                return;
            }
            let ttl = Duration::from_millis(ttl_ms).min(self.max_ttl);
            if ttl.is_zero() {
                self.entries.invalidate(&key);
                return;
            }
            let expires_at = Instant::now() + ttl;
            self.entries.insert(
                key.clone(),
                Entry {
                    value: value.clone(),
                    ttl,
                    expires_at,
                    weight,
                },
            );
            // Close the check-then-insert race: if an invalidating notification
            // arrived after the initial generation check and before our insert
            // landed, evict the entry so stale data cannot survive for its TTL.
            if let (Some(family), Requested(Some(then))) = (Family::of_method(method), requested)
                && self.generations[family as usize].load(Ordering::Acquire) != then
            {
                self.entries.invalidate(&key);
            }
        }

        /// Invalidate the entries a server notification obsoletes: each
        /// `*_list_changed` drops its capability's entries (`resources` also
        /// drops templates and reads — the resource set changed under them), and
        /// `resources/updated` drops every read entry.
        pub(crate) fn on_notification(&self, method: &str) {
            if let Some(family) = Family::of_notification(method) {
                self.generations[family as usize].fetch_add(1, Ordering::AcqRel);
            }
            match method {
                notification::TOOLS_LIST_CHANGED => self.drop_method(request::TOOLS_LIST),
                notification::PROMPTS_LIST_CHANGED => self.drop_method(request::PROMPTS_LIST),
                notification::RESOURCES_LIST_CHANGED => {
                    self.drop_method(request::RESOURCES_LIST);
                    self.drop_method(request::RESOURCES_TEMPLATES_LIST);
                    self.drop_method(request::RESOURCES_READ);
                }
                // The update invalidates a cached read "for that resource or a
                // sub-resource of it" (2026-07-28, server/utilities/caching), and
                // the URI it names "might be a sub-resource of the one that the
                // client actually subscribed to" (schema). The spec has no rule,
                // such as a path prefix, for which resources another contains, so
                // the client can't tell which cached reads hold the one named:
                // every cached read is dropped. A narrower rule could keep a stale
                // read that looks fresh, which is a correctness bug, where
                // dropping too much costs only a request. Don't narrow this
                // without a spec rule to point at.
                notification::RESOURCES_UPDATED => self.drop_method(request::RESOURCES_READ),
                _ => {}
            }
        }

        /// Drop every entry and bump all invalidation generations so any
        /// in-flight response started before `clear` is not stored late.
        pub(crate) fn clear(&self) {
            // An outstanding request must not refill a manually cleared cache.
            for generation in &self.generations {
                generation.fetch_add(1, Ordering::AcqRel);
            }
            self.entries.invalidate_all();
        }
    }

    impl Default for ResponseCache {
        fn default() -> Self {
            Self::with_config(false, CacheConfig::default())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn zero_or_missing_ttl_is_never_stored() {
            let cache = ResponseCache::default();
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 0 }),
                Requested(None),
            );
            cache.store("tools/list", None, &json!({ "tools": [] }), Requested(None));
            assert!(cache.get("tools/list", None).is_none());
        }

        #[test]
        fn without_one_principal_only_public_results_are_kept() {
            let cache = ResponseCache::new(true);
            let private = json!({ "tools": [], "ttlMs": 60_000 });
            cache.store("tools/list", None, &private, Requested(None));
            assert!(
                cache.get("tools/list", None).is_none(),
                "private is the default"
            );
            let public = json!({ "tools": [], "ttlMs": 60_000, "cacheScope": "public" });
            cache.store("tools/list", None, &public, Requested(None));
            assert!(cache.get("tools/list", None).is_some());
            cache.forget("tools/list");
            assert!(cache.get("tools/list", None).is_none());
        }

        /// A response requested before a `list_changed` and stored after it is
        /// not cached: it predates the change.
        #[test]
        fn a_response_that_predates_an_invalidation_is_not_stored() {
            let cache = ResponseCache::default();
            let requested = cache.requesting("tools/list");
            cache.on_notification(notification::TOOLS_LIST_CHANGED);
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 60_000 }),
                requested,
            );
            assert!(cache.get("tools/list", None).is_none());
            // Another family's notification doesn't spoil it.
            let requested = cache.requesting("tools/list");
            cache.on_notification(notification::PROMPTS_LIST_CHANGED);
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 60_000 }),
                requested,
            );
            assert!(cache.get("tools/list", None).is_some());
        }

        #[test]
        fn late_responses_cannot_refill_forgotten_pages_or_a_cleared_cache() {
            let cache = ResponseCache::default();
            let result = json!({ "ttlMs": 60_000 });
            let tools = cache.requesting(request::TOOLS_LIST);
            let prompts = cache.requesting(request::PROMPTS_LIST);
            cache.forget(request::TOOLS_LIST);
            cache.store(request::TOOLS_LIST, Some("next"), &result, tools);
            cache.store(request::PROMPTS_LIST, None, &result, prompts);
            assert!(cache.get(request::TOOLS_LIST, Some("next")).is_none());
            assert!(cache.get(request::PROMPTS_LIST, None).is_some());

            let read = cache.requesting(request::RESOURCES_READ);
            cache.clear();
            cache.store(request::RESOURCES_READ, Some("uri"), &result, read);
            assert!(cache.get(request::RESOURCES_READ, Some("uri")).is_none());
            assert!(cache.get(request::PROMPTS_LIST, None).is_none());
        }

        #[test]
        fn fresh_entries_hit_and_cursors_are_distinct_entries() {
            let cache = ResponseCache::default();
            let result = json!({ "tools": [], "ttlMs": 60_000 });
            cache.store("tools/list", None, &result, Requested(None));
            let hit = cache.get("tools/list", None).expect("cache hit");
            assert_eq!(hit["tools"], json!([]));
            let remaining = hit["ttlMs"].as_u64().expect("remaining ttlMs");
            assert!((1..=60_000).contains(&remaining), "remaining={remaining}");
            // A different discriminator (cursor) is a different entry.
            assert!(cache.get("tools/list", Some("page2")).is_none());
        }

        #[test]
        fn cache_hits_decrement_remaining_ttl_ms() {
            let cache = ResponseCache::default();
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 5_000 }),
                Requested(None),
            );
            std::thread::sleep(Duration::from_millis(60));
            let hit = cache.get("tools/list", None).expect("still fresh");
            let remaining = hit["ttlMs"].as_u64().expect("ttlMs");
            assert!(
                remaining < 4_990 && remaining > 0,
                "expected ttlMs to reflect remaining freshness, got {remaining}"
            );
        }

        #[test]
        fn uncacheable_or_rejected_store_evicts_existing_entry() {
            let cache = ResponseCache::default();
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["old"], "ttlMs": 60_000 }),
                Requested(None),
            );
            assert!(cache.get("tools/list", None).is_some());

            // ttlMs: 0 evicts the stale cached entry.
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["new"], "ttlMs": 0 }),
                Requested(None),
            );
            assert!(cache.get("tools/list", None).is_none());

            // Absent ttlMs also evicts.
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["v2"], "ttlMs": 60_000 }),
                Requested(None),
            );
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["v3"] }),
                Requested(None),
            );
            assert!(cache.get("tools/list", None).is_none());

            // public_only cache evicts a prior public entry when overwritten by private.
            let public_cache = ResponseCache::new(true);
            public_cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["pub"], "ttlMs": 60_000, "cacheScope": "public" }),
                Requested(None),
            );
            assert!(public_cache.get("tools/list", None).is_some());
            public_cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["priv"], "ttlMs": 60_000, "cacheScope": "private" }),
                Requested(None),
            );
            assert!(public_cache.get("tools/list", None).is_none());
        }

        #[test]
        fn serve_stale_on_error_returns_expired_entry_with_zero_ttl() {
            let cache = ResponseCache::with_config(
                false,
                CacheConfig::new().with_serve_stale_on_error(true),
            );
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": ["cached"], "ttlMs": 20 }),
                Requested(None),
            );
            assert!(cache.get("tools/list", None).is_some());
            std::thread::sleep(Duration::from_millis(45));
            assert!(
                cache.get("tools/list", None).is_none(),
                "expired for normal get"
            );
            let stale = cache
                .get_stale("tools/list", None)
                .expect("stale fallback available");
            assert_eq!(stale["tools"], json!(["cached"]));
            assert_eq!(stale["ttlMs"], json!(0));

            // Notification invalidation clears even stale fallback entries.
            cache.on_notification(notification::TOOLS_LIST_CHANGED);
            assert!(cache.get_stale("tools/list", None).is_none());
        }

        #[test]
        fn entries_expire_after_their_ttl() {
            let cache = ResponseCache::default();
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 15 }),
                Requested(None),
            );
            assert!(cache.get("tools/list", None).is_some(), "fresh: a hit");
            std::thread::sleep(Duration::from_millis(40));
            assert!(
                cache.get("tools/list", None).is_none(),
                "past ttlMs: a miss"
            );
        }

        /// The cache holds what fits its byte budget: a result past it isn't
        /// kept, and many results stay within it together.
        #[test]
        fn the_cache_stays_within_its_byte_budget() {
            let cache = ResponseCache::with_budget(false, 20_000);
            let item = |n: usize| json!({ "ttlMs": 60_000, "text": "x".repeat(n) });
            cache.store(
                "resources/read",
                Some("huge"),
                &item(50_000),
                Requested(None),
            );
            cache.entries.run_pending_tasks();
            assert!(cache.get("resources/read", Some("huge")).is_none());
            let cursor = "c".repeat(20_000);
            cache.store(
                request::TOOLS_LIST,
                Some(&cursor),
                &item(1),
                Requested(None),
            );
            assert!(cache.get(request::TOOLS_LIST, Some(&cursor)).is_none());
            for i in 0..100 {
                cache.store(
                    "resources/read",
                    Some(&format!("r{i}")),
                    &item(1_000),
                    Requested(None),
                );
            }
            cache.entries.run_pending_tasks();
            assert!(cache.entries.weighted_size() <= 20_000);
        }

        /// `ttlMs` is a hint; a server's "forever" is kept for at most `max_ttl`.
        #[test]
        fn a_ttl_is_capped() {
            let cache = ResponseCache::default();
            cache.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": u64::MAX }),
                Requested(None),
            );
            let entry = cache
                .entries
                .get(&("tools/list".to_owned(), None))
                .expect("stored");
            assert_eq!(entry.ttl, CacheConfig::DEFAULT_MAX_TTL);

            let custom = ResponseCache::with_config(
                false,
                CacheConfig::new().with_max_ttl(Duration::from_secs(30)),
            );
            custom.store(
                "tools/list",
                None,
                &json!({ "tools": [], "ttlMs": 120_000 }),
                Requested(None),
            );
            let entry = custom
                .entries
                .get(&("tools/list".to_owned(), None))
                .expect("stored");
            assert_eq!(entry.ttl, Duration::from_secs(30));
        }

        #[test]
        fn list_changed_invalidates_its_capability() {
            let cache = ResponseCache::default();
            let result = json!({ "ttlMs": 60_000 });
            cache.store(request::TOOLS_LIST, None, &result, Requested(None));
            cache.store(request::RESOURCES_LIST, None, &result, Requested(None));
            cache.store(
                request::RESOURCES_TEMPLATES_LIST,
                None,
                &result,
                Requested(None),
            );
            cache.store(
                request::RESOURCES_READ,
                Some("file:///a"),
                &result,
                Requested(None),
            );
            cache.store(request::PROMPTS_LIST, None, &result, Requested(None));

            cache.on_notification(notification::TOOLS_LIST_CHANGED);
            assert!(cache.get(request::TOOLS_LIST, None).is_none());
            assert!(cache.get(request::PROMPTS_LIST, None).is_some());

            cache.on_notification(notification::RESOURCES_LIST_CHANGED);
            assert!(cache.get(request::RESOURCES_LIST, None).is_none());
            assert!(cache.get(request::RESOURCES_TEMPLATES_LIST, None).is_none());
            assert!(
                cache
                    .get(request::RESOURCES_READ, Some("file:///a"))
                    .is_none()
            );
            assert!(cache.get(request::PROMPTS_LIST, None).is_some());

            // The prompts branch fires too (each capability invalidates only its own).
            cache.store(request::TOOLS_LIST, None, &result, Requested(None));
            cache.on_notification(notification::PROMPTS_LIST_CHANGED);
            assert!(cache.get(request::PROMPTS_LIST, None).is_none());
            assert!(cache.get(request::TOOLS_LIST, None).is_some());
        }

        #[test]
        fn resources_updated_invalidates_every_cached_read() {
            let cache = ResponseCache::default();
            let result = json!({ "ttlMs": 60_000 });
            for uri in ["file:///dir", "file:///dir/a", "file:///b"] {
                cache.store(request::RESOURCES_READ, Some(uri), &result, Requested(None));
            }
            cache.store(request::RESOURCES_LIST, None, &result, Requested(None));
            // An update for a sub-resource: the cached read of its parent holds it.
            cache.on_notification(notification::RESOURCES_UPDATED);
            for uri in ["file:///dir", "file:///dir/a", "file:///b"] {
                assert!(
                    cache.get(request::RESOURCES_READ, Some(uri)).is_none(),
                    "{uri} is still cached"
                );
            }
            // A resource changed, not the set of them.
            assert!(cache.get(request::RESOURCES_LIST, None).is_some());
        }

        #[test]
        fn clear_and_forget_prevent_stale_in_flight_stores() {
            let cache = ResponseCache::default();
            let stale = json!({ "tools": [{ "name": "old" }], "ttlMs": 60_000 });
            let fresh = json!({ "tools": [{ "name": "new" }], "ttlMs": 60_000 });

            let before_clear = cache.requesting(request::TOOLS_LIST);
            cache.clear();
            cache.store(request::TOOLS_LIST, None, &stale, before_clear);
            assert!(cache.get(request::TOOLS_LIST, None).is_none());

            let before_forget = cache.requesting(request::TOOLS_LIST);
            cache.forget(request::TOOLS_LIST);
            cache.store(request::TOOLS_LIST, None, &stale, before_forget);
            assert!(cache.get(request::TOOLS_LIST, None).is_none());

            let after_forget = cache.requesting(request::TOOLS_LIST);
            cache.store(request::TOOLS_LIST, None, &fresh, after_forget);
            let hit = cache.get(request::TOOLS_LIST, None).expect("fresh cached");
            assert_eq!(hit["tools"], fresh["tools"]);
            assert!(
                hit["ttlMs"]
                    .as_u64()
                    .is_some_and(|ms| (1..=60_000).contains(&ms))
            );
        }

        #[test]
        fn oversized_entry_is_skipped_without_storing() {
            let cache = ResponseCache::with_budget(false, 256);
            let huge = json!({ "ttlMs": 60_000, "text": "x".repeat(512) });
            cache.store("resources/read", Some("big"), &huge, Requested(None));
            assert!(cache.get("resources/read", Some("big")).is_none());
            assert_eq!(cache.entries.entry_count(), 0);
        }
    }
} // mod imp

#[cfg(feature = "cache")]
pub(crate) use imp::ResponseCache;

#[cfg(not(feature = "cache"))]
mod noop {
    use serde_json::Value;

    use super::CacheConfig;

    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Requested;

    #[derive(Debug, Default)]
    pub(crate) struct ResponseCache;

    impl ResponseCache {
        pub(crate) fn with_config(_public_only: bool, _config: CacheConfig) -> Self {
            Self
        }
        pub(crate) fn invalidate(&self, _method: &str, _discriminator: Option<&str>) {}
        pub(crate) fn forget(&self, _method: &str) {}
        pub(crate) fn get(&self, _method: &str, _discriminator: Option<&str>) -> Option<Value> {
            None
        }
        pub(crate) fn get_stale(
            &self,
            _method: &str,
            _discriminator: Option<&str>,
        ) -> Option<Value> {
            None
        }
        pub(crate) fn requesting(&self, _method: &str) -> Requested {
            Requested
        }
        pub(crate) fn store(
            &self,
            _method: &str,
            _discriminator: Option<&str>,
            _value: &Value,
            _requested: Requested,
        ) {
        }
        pub(crate) fn on_notification(&self, _method: &str) {}
        pub(crate) fn clear(&self) {}
    }
}

#[cfg(not(feature = "cache"))]
pub(crate) use noop::ResponseCache;
