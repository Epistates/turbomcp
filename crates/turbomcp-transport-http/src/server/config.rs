//! [`HttpConfig`] and the Origin/Host policies it carries.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderValue, Method, header};
use ipnet::IpNet;
use tokio_util::task::TaskTracker;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
use turbomcp_service::{AsyncRateLimiter, CancellationToken, HttpAuthenticator, SessionTerminator};

#[cfg(feature = "websocket-server")]
use super::WebSocketConfig;
use super::resume::EventStore;
use crate::headers;

/// Default keep-alive comment interval — short enough to outlive common
/// proxy/LB idle timeouts (often 30–60s).
pub(super) const DEFAULT_SSE_KEEPALIVE: Duration = Duration::from_secs(15);

/// Default time a request runs before its response becomes an SSE stream.
pub(super) const DEFAULT_SSE_UPGRADE_AFTER: Duration = Duration::from_secs(5);

/// How long a detached, resumable `GET` stream waits to be resumed.
pub(super) const DEFAULT_DETACHED_STREAM_TTL: Duration = Duration::from_secs(5 * 60);

/// Default grace period `DELETE` waits for a terminated session's in-flight
/// handlers to wind down before answering `204 No Content`.
pub(super) const DEFAULT_SESSION_CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Default idle timeout before the periodic sweeper closes an inactive
/// session's streams and resumable state (matches `SessionStore`'s default).
pub(super) const DEFAULT_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Default file permission mode for bound Unix domain sockets (`0600`).
#[cfg(unix)]
pub(super) const DEFAULT_UNIX_SOCKET_MODE: u32 = 0o600;

/// Where a request's `Origin` header is checked against (DNS-rebinding guard).
#[derive(Clone, Debug)]
pub(super) enum OriginPolicy {
    /// Reject any request whose `Origin` isn't in this list. An empty list lets
    /// only `Origin`-less (non-browser) clients through — the secure default.
    Allowlist(Vec<String>),
    /// Accept any `Origin` (development only).
    Any,
}

impl OriginPolicy {
    /// The CORS layer for the origins this policy admits, if it admits any.
    ///
    /// An allowed origin is only ever a browser, and a browser can't call a
    /// cross-origin endpoint without CORS, so the two are one setting. The
    /// preflight answer lists `Authorization` by name: a `*` in
    /// `Access-Control-Allow-Headers` does not cover it (Fetch standard), so
    /// the permissive layer this replaces broke bearer auth, the MCP
    /// authorization spec's only mechanism, in every browser. Request headers
    /// are mirrored so each tool's `Mcp-Param-*` names pass, and the headers a
    /// client has to read (`Mcp-Session-Id`, `WWW-Authenticate`,
    /// `Retry-After`) are exposed.
    pub(super) fn cors_layer(&self) -> Option<CorsLayer> {
        let origins = match self {
            Self::Any => AllowOrigin::any(),
            Self::Allowlist(list) if list.is_empty() => return None,
            Self::Allowlist(list) => {
                AllowOrigin::list(list.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
            }
        };
        Some(
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods([Method::GET, Method::POST, Method::DELETE])
                .allow_headers(AllowHeaders::mirror_request())
                .expose_headers([
                    headers::SESSION_ID,
                    headers::PROTOCOL_VERSION,
                    header::WWW_AUTHENTICATE,
                    header::RETRY_AFTER,
                ]),
        )
    }
}

/// Where a request's `Host` header is checked against — DNS-rebinding defense in
/// depth, complementing [`OriginPolicy`] for non-browser clients that can spoof
/// `Host` (the `Origin` guard only covers browsers).
#[derive(Clone, Debug)]
pub(super) enum HostPolicy {
    /// No explicit policy configured: when [`Http`](crate::Http) binds to a
    /// loopback address (`127.0.0.1` / `::1`), this automatically upgrades to a
    /// loopback allowlist (`localhost`, `127.0.0.1`, `[::1]`) against DNS
    /// rebinding; when mounted via [`service`](crate::service) or bound to a
    /// non-loopback address, any `Host` is accepted unless pinned.
    Default,
    /// Explicitly accept any `Host` (suited to deployments behind a proxy or
    /// load balancer that rewrites `Host`).
    Any,
    /// Reject any request whose `Host` isn't in this list. Lets a server that
    /// knows its expected host(s) refuse a spoofed `Host`.
    Allowlist(Vec<String>),
}

/// The well-known path RFC 9728 Protected Resource Metadata is served at.
pub(super) const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";

/// Configuration for the HTTP endpoint. Construct with [`HttpConfig::new`] and
/// chain the builder methods.
#[derive(Clone)]
pub struct HttpConfig {
    pub(super) max_connections: usize,
    pub(super) max_connections_per_ip: usize,
    pub(super) header_read_timeout: Duration,
    pub(super) max_concurrent_requests: usize,
    pub(super) max_in_flight_per_client: usize,
    pub(super) max_streams: usize,
    pub(super) max_streams_per_client: usize,
    pub(super) max_detached_streams: usize,
    pub(super) request_timeout: Duration,
    pub(super) shutdown_timeout: Duration,
    pub(super) path: String,
    pub(super) max_body_bytes: usize,
    pub(super) origins: OriginPolicy,
    pub(super) hosts: HostPolicy,
    pub(super) shutdown: CancellationToken,
    pub(super) sse_keepalive: Duration,
    pub(super) sse_upgrade_after: Duration,
    pub(super) authenticator: Option<Arc<dyn HttpAuthenticator>>,
    pub(super) rate_limiter: Option<Arc<dyn AsyncRateLimiter>>,
    pub(super) ip_rate_limiter: Option<Arc<dyn AsyncRateLimiter>>,
    pub(super) session_terminator: Option<Arc<dyn SessionTerminator>>,
    pub(super) trusted_proxies: Vec<IpNet>,
    pub(super) health_path: Option<String>,
    pub(super) server_card: Option<turbomcp_protocol::server_card::ServerCard>,
    pub(super) calls: TaskTracker,
    pub(super) event_store: Option<Arc<dyn EventStore>>,
    pub(super) sse_polling: Option<SsePolling>,
    pub(super) detached_stream_ttl: Duration,
    pub(super) session_close_grace: Duration,
    pub(super) session_idle_timeout: Option<Duration>,
    pub(super) session_sweep_interval: Option<Duration>,
    pub(super) allow_unauthenticated_remote: bool,
    #[cfg(unix)]
    pub(super) unix_socket_mode: u32,
    #[cfg(feature = "websocket-server")]
    pub(super) websocket: Option<WebSocketConfig>,
}

/// Server-initiated polling of resumable streams (`2025-11-25` §Sending
/// Messages to the Server, SEP-1699): see [`HttpConfig::with_sse_polling`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SsePolling {
    /// How long a response stream's connection stays open.
    pub close_after: Duration,
    /// The `retry` the client waits before polling the stream back.
    pub retry: Duration,
}

impl SsePolling {
    /// Close each connection after `close_after`, asking the client to come
    /// back after `retry`.
    #[must_use]
    pub fn new(close_after: Duration, retry: Duration) -> Self {
        Self { close_after, retry }
    }
}

impl core::fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut f = f.debug_struct("HttpConfig");
        f.field("path", &self.path)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("max_in_flight_per_client", &self.max_in_flight_per_client)
            .field("max_streams", &self.max_streams)
            .field("max_streams_per_client", &self.max_streams_per_client)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("origins", &self.origins)
            .field("hosts", &self.hosts)
            .field("sse_keepalive", &self.sse_keepalive)
            .field("sse_upgrade_after", &self.sse_upgrade_after)
            .field("authenticator", &self.authenticator.is_some())
            .field("rate_limiter", &self.rate_limiter.is_some())
            .field("ip_rate_limiter", &self.ip_rate_limiter.is_some())
            .field("session_terminator", &self.session_terminator.is_some())
            .field("trusted_proxies", &self.trusted_proxies)
            .field("health_path", &self.health_path)
            .field("event_store", &self.event_store.is_some())
            .field("sse_polling", &self.sse_polling)
            .field("detached_stream_ttl", &self.detached_stream_ttl)
            .field("session_close_grace", &self.session_close_grace)
            .field("session_idle_timeout", &self.session_idle_timeout)
            .field(
                "allow_unauthenticated_remote",
                &self.allow_unauthenticated_remote,
            );
        #[cfg(unix)]
        f.field(
            "unix_socket_mode",
            &format_args!("{:#o}", self.unix_socket_mode),
        );
        #[cfg(feature = "websocket-server")]
        f.field("websocket", &self.websocket);
        f.finish()
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            max_connections: 4096,
            max_connections_per_ip: 128,
            header_read_timeout: Duration::from_secs(30),
            max_concurrent_requests: 1024,
            max_in_flight_per_client: 256,
            max_streams: 1024,
            max_streams_per_client: 64,
            max_detached_streams: 256,
            request_timeout: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(30),
            path: "/mcp".to_owned(),
            max_body_bytes: 1 << 20, // 1 MiB
            origins: OriginPolicy::Allowlist(Vec::new()),
            hosts: HostPolicy::Default,
            shutdown: CancellationToken::new(),
            sse_keepalive: DEFAULT_SSE_KEEPALIVE,
            sse_upgrade_after: DEFAULT_SSE_UPGRADE_AFTER,
            authenticator: None,
            rate_limiter: None,
            ip_rate_limiter: None,
            session_terminator: None,
            trusted_proxies: Vec::new(),
            health_path: None,
            server_card: None,
            calls: TaskTracker::new(),
            // Resumable by default, within the store's byte budget: the
            // `2025-11-25` transport SHOULD prime each stream, and an event
            // id is only honest with a replay behind it.
            event_store: Some(Arc::new(super::resume::InMemoryEventStore::default())),
            sse_polling: None,
            detached_stream_ttl: DEFAULT_DETACHED_STREAM_TTL,
            session_close_grace: DEFAULT_SESSION_CLOSE_GRACE,
            session_idle_timeout: Some(DEFAULT_SESSION_IDLE_TIMEOUT),
            session_sweep_interval: None,
            allow_unauthenticated_remote: false,
            #[cfg(unix)]
            unix_socket_mode: DEFAULT_UNIX_SOCKET_MODE,
            #[cfg(feature = "websocket-server")]
            websocket: None,
        }
    }
}

impl HttpConfig {
    /// Bound requests in flight (default 1024): from admission until the
    /// response has been sent, including a tool call whose response streams.
    /// Over it, a request gets `503` + `Retry-After`.
    ///
    /// Long-lived streams (a legacy `GET` stream, a `subscriptions/listen`
    /// stream) don't count here once open: they have
    /// [their own budget](Self::with_max_streams).
    ///
    /// This and [`with_max_body_bytes`](Self::with_max_body_bytes) together
    /// bound the memory requests hold: a parsed body takes up to about 16
    /// times its size, so the defaults allow on the order of 16 GiB while
    /// slow handlers hold every slot. Size both to the memory you have.
    #[must_use]
    pub fn with_max_in_flight(mut self, limit: usize) -> Self {
        self.max_concurrent_requests = limit.max(1);
        self
    }

    /// Bound the `POST` requests one caller may have in flight (default
    /// 256, a quarter of the [default pool](Self::with_max_in_flight)): per
    /// authenticated subject, or per client IP for anonymous callers (an
    /// IPv6 client by its `/64`; see
    /// [`with_trusted_proxies`](Self::with_trusted_proxies)). Over it, a
    /// request gets `429` + `Retry-After`. A call on a session that runs on
    /// after its client hangs up keeps its place, so without this one client
    /// could start slow calls, disconnect, and leave every other client
    /// refused until they finished. A caller with neither an identity nor a
    /// peer address is held to [`with_max_in_flight`](Self::with_max_in_flight)
    /// only.
    ///
    /// Raise it for a caller that carries many users under one identity (a
    /// gateway with a shared credential).
    #[must_use]
    pub fn with_max_in_flight_per_client(mut self, limit: usize) -> Self {
        self.max_in_flight_per_client = limit.max(1);
        self
    }

    /// Bound open long-lived streams, legacy `GET` and `subscriptions/listen`
    /// together (default 1024). Over it, a new stream gets `503` +
    /// `Retry-After`.
    #[must_use]
    pub fn with_max_streams(mut self, limit: usize) -> Self {
        self.max_streams = limit.max(1);
        self
    }

    /// Bound the long-lived streams one caller may hold open (default 64):
    /// per authenticated subject, or per client IP for anonymous callers
    /// (see [`with_trusted_proxies`](Self::with_trusted_proxies)). Over it, a
    /// new stream gets `429`. Without this, one client could hold every
    /// stream the endpoint allows. A caller with neither an identity nor a
    /// peer address is held to [`with_max_streams`](Self::with_max_streams) only.
    ///
    /// Behind a reverse proxy, configure the proxy's addresses with
    /// `with_trusted_proxies`: otherwise every anonymous caller is the proxy's
    /// address and they share one budget. An IPv6 client counts by its `/64`.
    #[must_use]
    pub fn with_max_streams_per_client(mut self, limit: usize) -> Self {
        self.max_streams_per_client = limit.max(1);
        self
    }
    /// Deadline to be admitted, authenticate, read the request, and send
    /// response headers (default 60 s). It does not bound how long a request
    /// runs: a request still working after
    /// [`with_sse_upgrade_after`](Self::with_sse_upgrade_after) has its headers sent
    /// then, and keeps its connection open with keep-alives until it answers.
    /// When the deadline passes first, the client gets `504` with a JSON-RPC
    /// error body.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
    /// Maximum drain time after shutdown is requested.
    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Default configuration: `POST /mcp`, 1 MiB body limit, Origin-less only.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The most TCP connections served at once (default 4,096). At the cap
    /// the listener stops accepting until one closes, so connections that
    /// never send a request can't exhaust file descriptors and memory: the
    /// request limits only see a connection once it has sent one. Applies to
    /// the listener [`Http`](crate::Http) runs, not to a
    /// [`service`](crate::service) you serve yourself.
    #[must_use]
    pub fn with_max_connections(mut self, limit: usize) -> Self {
        self.max_connections = limit.max(1);
        self
    }

    /// The most concurrent TCP connections accepted from any one client
    /// (default 128). Over it, a new connection from that client is closed at
    /// once, so a single host cannot starve the listener's connection slots.
    /// A client is its socket peer's address, an IPv6 one by its `/64`.
    ///
    /// A peer listed in [`with_trusted_proxies`](Self::with_trusted_proxies)
    /// is not held to this: its connections carry every client behind it,
    /// and the request and stream limits count those by the address it
    /// forwards. Behind a reverse proxy, list it there, or the whole server
    /// is capped at this many connections. Applies to the listener
    /// [`Http`](crate::Http) runs.
    #[must_use]
    pub fn with_max_connections_per_ip(mut self, limit: usize) -> Self {
        self.max_connections_per_ip = limit.max(1);
        self
    }

    /// Bound the session `GET` streams waiting, with no connection attached,
    /// for their clients to resume them (default 256; needs an
    /// [event store](Self::with_event_store)). Each caller may hold its
    /// [per-client share](Self::with_max_streams_per_client) of them. A
    /// stream that loses its connection when there is no room ends instead
    /// of waiting, and its client opens a fresh one. A stream with a
    /// connection attached doesn't count: those are bounded by
    /// [`with_max_streams`](Self::with_max_streams).
    #[must_use]
    pub fn with_max_detached_streams(mut self, limit: usize) -> Self {
        self.max_detached_streams = limit.max(1);
        self
    }

    /// How long a connection may take to send a request's headers, counted
    /// from when it is ready for one, so it also bounds an idle keep-alive
    /// connection (default 30 s). A peer sending a byte every few seconds is
    /// closed instead of holding a connection open indefinitely. An HTTP/2
    /// connection with no request open for this long is closed as well, and
    /// one whose peer stops answering pings. Applies to the listener
    /// [`Http`](crate::Http) runs.
    #[must_use]
    pub fn with_header_read_timeout(mut self, timeout: Duration) -> Self {
        self.header_read_timeout = timeout;
        self
    }

    /// Set the endpoint path (default `/mcp`), a literal path.
    ///
    /// # Panics
    /// If `path` does not start with `/`, or reads as a route pattern: a
    /// `{…}` capture, or a segment starting with `:` or `*`. The router would
    /// panic on the last two later, or match more than the one path.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        let path = path.into();
        assert!(
            path.starts_with('/'),
            "HttpConfig::with_path: `{path}` must start with `/`"
        );
        assert!(
            !path.contains(['{', '}'])
                && !path
                    .split('/')
                    .any(|segment| segment.starts_with([':', '*'])),
            "HttpConfig::with_path: `{path}` must be a literal path, with no `{{…}}` \
             capture and no segment starting with `:` or `*`"
        );
        self.path = path;
        self
    }

    /// Set the maximum accepted request-body size in bytes (default 1 MiB).
    #[must_use]
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    /// Add an allowed `Origin` (e.g. `https://app.example.com`), compared as
    /// an origin: scheme, host (case-insensitively) and port, a default port
    /// the same as none. Browsers on it get CORS headers too.
    ///
    /// # Panics
    /// If `origin` is not a `scheme://host[:port]` origin: an entry that can
    /// never match is a configuration mistake better found at startup.
    #[must_use]
    pub fn with_allowed_origin(mut self, origin: impl Into<String>) -> Self {
        let origin = origin.into();
        let normalized = super::guards::normalized_origin(&origin)
            .unwrap_or_else(|| panic!("with_allowed_origin: `{origin}` is not an origin"));
        match &mut self.origins {
            OriginPolicy::Allowlist(list) => list.push(normalized),
            OriginPolicy::Any => {}
        }
        self
    }

    /// Accept requests from any `Origin` (development only), with CORS
    /// headers for all of them.
    #[must_use]
    pub fn with_any_origin_allowed(mut self) -> Self {
        self.origins = OriginPolicy::Any;
        self
    }

    /// Add an allowed `Host`: a host (`mcp.example.com`, `localhost`), which
    /// matches it on any port, or a host and port (`localhost:8080`), which
    /// matches only that port. By default, an endpoint that [`Http`](crate::Http)
    /// serves on a loopback address accepts only `localhost`, `127.0.0.1` and
    /// `[::1]`, and any other endpoint accepts any `Host`. Once at least one
    /// host is allow-listed, a request whose `Host` isn't listed is rejected
    /// with `403`. Combined with [`with_allowed_origin`](Self::with_allowed_origin) this
    /// hardens the server against DNS-rebinding (a spoofed `Host`/`Origin` from
    /// a non-browser client is refused). Leave unset behind a trusted proxy that
    /// rewrites `Host`.
    #[must_use]
    pub fn with_allowed_host(mut self, host: impl Into<String>) -> Self {
        match &mut self.hosts {
            HostPolicy::Allowlist(list) => list.push(host.into()),
            HostPolicy::Default | HostPolicy::Any => {
                self.hosts = HostPolicy::Allowlist(vec![host.into()])
            }
        }
        self
    }

    /// Explicitly accept any `Host` header, including on loopback bindings
    /// (which otherwise default to a loopback `Host` allowlist against DNS
    /// rebinding). Use this behind a trusted reverse proxy or load balancer
    /// that forwards an external `Host` to a loopback listener.
    #[must_use]
    pub fn with_any_host_allowed(mut self) -> Self {
        self.hosts = HostPolicy::Any;
        self
    }

    /// Provide a cancellation token; firing it triggers axum's graceful shutdown.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// A clone of the configured shutdown token (a fresh, never-fired token by
    /// default), for callers coordinating their own teardown.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// How long a request may run before its response becomes an SSE stream
    /// (default 5 s). A request that answers sooner, and sends nothing on the
    /// way, gets a plain JSON response.
    ///
    /// A tool that works for minutes without a word used to hold its
    /// response headers back all that time, and the request deadline (or any
    /// proxy's idle timeout in front, typically 60 s) cut it off with a bare
    /// `504` and cancelled the work. Once the stream is open, keep-alive
    /// comments hold the connection until the result arrives. Keep this well
    /// under [`with_request_timeout`](Self::with_request_timeout) and any proxy's idle
    /// timeout.
    ///
    /// On `2026-07-28`, errors that carry an HTTP status (`-32601` is `404`)
    /// only get it when they arrive before the upgrade; after it, the status
    /// line has been sent and the error travels in the stream.
    #[must_use]
    pub fn with_sse_upgrade_after(mut self, after: Duration) -> Self {
        self.sse_upgrade_after = after;
        self
    }

    /// Set the SSE keep-alive comment interval (default 15s). Keep it shorter
    /// than the idle timeout of any proxy in front of the server.
    #[must_use]
    pub fn with_sse_keepalive(mut self, interval: Duration) -> Self {
        self.sse_keepalive = interval;
        self
    }

    /// Protect the endpoint as an OAuth 2.1 resource server: every `POST`/`GET`
    /// must carry a valid `Authorization: Bearer` token (validated by
    /// `authenticator`, e.g. `turbomcp_auth::ResourceServer`), and the RFC
    /// 9728 metadata document is served at
    /// `/.well-known/oauth-protected-resource`. Unauthenticated requests get
    /// the `401`/`403` + `WWW-Authenticate` challenges. stdio is unaffected
    /// (the MCP spec has no stdio auth).
    #[must_use]
    pub fn with_authenticator(mut self, authenticator: Arc<dyn HttpAuthenticator>) -> Self {
        self.authenticator = Some(authenticator);
        self
    }

    /// Rate-limit the endpoint. Each request is charged against an
    /// identity-derived [`RateKey`](turbomcp_service::RateKey) — per authenticated subject when the
    /// request carries a valid bearer token, otherwise per source IP — and an
    /// over-budget request gets `429 Too Many Requests` + `Retry-After` before
    /// it ever reaches a handler. Pair with
    /// [`GovernorRateLimiter`](turbomcp_service::GovernorRateLimiter) for the
    /// in-process default, or pass an
    /// [`AsyncRateLimiter`] backed by a store several instances share. stdio
    /// is never rate-limited (single trusted local connection).
    #[must_use]
    pub fn with_rate_limiter<L>(mut self, rate_limiter: Arc<L>) -> Self
    where
        L: AsyncRateLimiter + ?Sized + 'static,
    {
        self.rate_limiter = Some(Arc::new(rate_limiter));
        self
    }

    /// Rate-limit by source IP *before* anything else happens: before the
    /// body is read, before a bearer token is verified. Every request is
    /// charged against [`RateKey::Ip`](turbomcp_service::RateKey::Ip) (or [`RateKey::Global`](turbomcp_service::RateKey::Global) with no peer
    /// address), and an over-budget one gets `429` + `Retry-After`.
    ///
    /// [`with_rate_limiter`](Self::with_rate_limiter) charges authenticated
    /// callers per subject, which only works once the token is verified, so a
    /// flood of bad tokens never reaches it: each still costs a signature
    /// check (and a body parse) and is never throttled. This is the cheap
    /// first gate for that. Keep its quota generous, since callers behind one
    /// NAT share it.
    #[must_use]
    pub fn with_ip_rate_limiter<L>(mut self, rate_limiter: Arc<L>) -> Self
    where
        L: AsyncRateLimiter + ?Sized + 'static,
    {
        self.ip_rate_limiter = Some(Arc::new(rate_limiter));
        self
    }

    /// Trust these proxies to set `X-Forwarded-For`: addresses or CIDR ranges
    /// (anything that converts into an [`IpNet`], so a plain [`IpAddr`](std::net::IpAddr) works
    /// too). When the direct socket peer is one of them, the client IP used
    /// for rate limiting is taken from the right of the `X-Forwarded-For`
    /// chain (the first hop not itself trusted) instead of the proxy's own
    /// address. Every `X-Forwarded-For` line counts, in order: a proxy that
    /// appends a new line rather than extending the client's is common, and
    /// reading only the first let a client name any address it liked.
    /// Spoofable if you list an address that isn't actually your proxy; list
    /// only your real front ends. Empty (default) means the raw socket peer is
    /// always used.
    #[must_use]
    pub fn with_trusted_proxies<I, N>(mut self, proxies: I) -> Self
    where
        I: IntoIterator<Item = N>,
        N: Into<IpNet>,
    {
        self.trusted_proxies = proxies.into_iter().map(Into::into).collect();
        self
    }

    /// Serve a health check at `path` (e.g. `/healthz`): `GET` answers `200`
    /// `{"status":"ok"}` while the endpoint serves and `503`
    /// `{"status":"draining"}` once shutdown begins, so a load balancer stops
    /// sending new traffic before connections are closed. It needs no
    /// authentication and passes the Origin and Host checks untouched (a load
    /// balancer sends neither). It also skips the per-IP rate limit, the
    /// request pool and the request timeout, so an orchestrator's probes
    /// still answer when the endpoint is saturated. A connection that carries
    /// it still counts toward
    /// [`with_max_connections_per_ip`](Self::with_max_connections_per_ip).
    #[must_use]
    pub fn with_health_check(mut self, path: impl Into<String>) -> Self {
        self.health_path = Some(path.into());
        self
    }

    /// Publish `card` (SEP-2127) at `GET {path}/server-card`, the location
    /// MCP reserves for it, for clients and registries to discover before
    /// they connect.
    ///
    /// What the card leaves unset is filled from the running server, so it
    /// can't contradict what `server/discover` says: `version`, `title`,
    /// `description`, `websiteUrl` and `icons` from its `serverInfo`, and each
    /// remote's `supportedProtocolVersions` from the revisions it serves. The
    /// name (reverse DNS) and the public URL of each remote are yours to set:
    /// behind a proxy the server can't know them.
    ///
    /// The card is public and read-only: it is served to any origin without
    /// authentication, as `application/mcp-server-card+json`, cacheable for an
    /// hour with an `ETag` (`If-None-Match` answers `304`), and it counts
    /// against the per-IP limit. It must carry no credentials or per-user data.
    ///
    /// # Errors
    /// A field the card sets breaks the card's constraints (a name that isn't
    /// reverse DNS, a description over 100 characters, a remote URL that isn't
    /// `http(s)://` or a `{variable}`).
    pub fn with_server_card(
        mut self,
        card: turbomcp_protocol::server_card::ServerCard,
    ) -> Result<Self, turbomcp_protocol::server_card::ServerCardError> {
        // What the server will fill in can't be checked yet; the rest can.
        let mut probe = card.clone();
        if probe.version.is_empty() {
            probe.version = "0".into();
        }
        if probe.description.is_empty() {
            probe.description = "-".into();
        }
        probe.validate()?;
        self.server_card = Some(card);
        Ok(self)
    }

    /// Make response streams on a session (`2025-06-18` / `2025-11-25`)
    /// resumable, keeping their events in `store`
    /// ([`InMemoryEventStore`](crate::InMemoryEventStore) is the bundled one).
    ///
    /// Such a stream carries an event id on every event (and, on
    /// `2025-11-25`, opens with the priming event the transport SHOULD send);
    /// a client that loses the connection sends `GET` with `Last-Event-ID`
    /// and is caught up on what it missed, then follows the rest live. A call
    /// on a session already runs on after its client disconnects; this is
    /// what lets its response still reach the client. On by default with an
    /// [`InMemoryEventStore`](crate::InMemoryEventStore) (64 MiB at most);
    /// set your own to share it across replicas or bound it differently.
    #[must_use]
    pub fn with_event_store(mut self, store: Arc<dyn EventStore>) -> Self {
        self.event_store = Some(store);
        self
    }

    /// Don't make response streams resumable: no event store, no event ids
    /// (an id is a promise of replay), no priming event.
    #[must_use]
    pub fn without_event_store(mut self) -> Self {
        self.event_store = None;
        self
    }

    /// Don't hold resumable streams open (needs an
    /// [event store](Self::with_event_store)): each `2025-11-25` response
    /// stream's connection closes after `polling.close_after`, with a `retry` field,
    /// and the client polls it back with `Last-Event-ID` ("the server MAY
    /// close the connection (without terminating the SSE stream) at any time
    /// in order to avoid holding a long-lived connection"). Nothing is lost:
    /// the stream keeps recording while no connection carries it. Useful
    /// behind proxies and load balancers that cut idle or long connections
    /// anyway. A `2025-06-18` stream runs to its response, as that revision
    /// asks. Off by default.
    #[must_use]
    pub fn with_sse_polling(mut self, polling: SsePolling) -> Self {
        self.sse_polling = Some(polling);
        self
    }

    /// How long a session's `GET` stream keeps recording after its client
    /// disconnects, waiting to be resumed (default 5 minutes; needs an
    /// [event store](Self::with_event_store)). Past it, the stream ends and
    /// what was recorded for it is dropped.
    #[must_use]
    pub fn with_detached_stream_ttl(mut self, ttl: Duration) -> Self {
        self.detached_stream_ttl = ttl;
        self
    }

    /// Also accept WebSocket connections, on `websocket`'s path (feature
    /// `websocket-server`, or `websocket`). Every guard this config sets
    /// applies to the upgrade.
    #[cfg(feature = "websocket-server")]
    #[cfg_attr(docsrs, doc(cfg(feature = "websocket-server")))]
    #[must_use]
    pub fn with_websocket(mut self, websocket: WebSocketConfig) -> Self {
        self.websocket = Some(websocket);
        self
    }

    /// Honor client-initiated session termination with `terminator`: a
    /// `DELETE` carrying an `Mcp-Session-Id` ends that `2025-11-25` session
    /// (dropping its state and subscription routes) and answers `204`; an
    /// unknown session answers `404`. A server built by `turbomcp-server`
    /// supplies its own, so this is for replacing it. Without one, `DELETE`
    /// answers `405` (the spec permits a server refusing termination).
    #[must_use]
    pub fn with_session_terminator(mut self, terminator: Arc<dyn SessionTerminator>) -> Self {
        self.session_terminator = Some(terminator);
        self
    }

    /// How long `DELETE` waits for a terminated session's in-flight handlers
    /// to finish after cancelling them before answering `204 No Content`
    /// (default 5 s).
    #[must_use]
    pub fn with_session_close_grace(mut self, grace: Duration) -> Self {
        self.session_close_grace = grace;
        self
    }

    /// How long an inactive session stays live before the periodic sweeper
    /// closes its streams, resumable store, and server session (default 1 hour;
    /// `None` disables the periodic sweeper).
    ///
    /// By default the sweeper ticks every `(idle_timeout / 4).clamp(5s, 60s)`.
    #[must_use]
    pub fn with_session_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.session_idle_timeout = timeout;
        self
    }

    /// Override the periodic idle-session sweep tick interval (defaults to
    /// `(idle_timeout / 4).clamp(5s, 60s)`). Useful in tests or short-TTL
    /// deployments that need sub-5-second sweep cadence.
    #[must_use]
    pub fn with_session_sweep_interval(mut self, interval: Duration) -> Self {
        self.session_sweep_interval = Some(interval.max(Duration::from_millis(1)));
        self
    }

    /// Allow serving on a non-loopback network address without an
    /// [`HttpAuthenticator`] configured (default `false`).
    ///
    /// By default, [`Http`](crate::Http) refuses to serve on a non-loopback
    /// address (`0.0.0.0`, `[::]`, or any routable interface) when no
    /// authenticator is configured, preventing accidental network exposure of
    /// MCP tools. Loopback binds (`127.0.0.1`, `::1`) and Unix domain sockets
    /// are permitted without authentication by default.
    #[must_use]
    pub fn with_unauthenticated_remote_allowed(mut self, allowed: bool) -> Self {
        self.allow_unauthenticated_remote = allowed;
        self
    }

    /// File permission mode applied to Unix domain sockets created by
    /// [`Http::bind_unix`](crate::Http::bind_unix) (default `0o600`, owner
    /// read/write only).
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    #[must_use]
    pub fn with_unix_socket_mode(mut self, mode: u32) -> Self {
        self.unix_socket_mode = mode;
        self
    }
}
