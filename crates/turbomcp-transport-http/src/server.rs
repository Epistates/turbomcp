//! The server half: an axum endpoint that drives an [`McpService`].

mod body;
mod card;
mod config;
#[cfg(fuzzing)]
pub(crate) mod fuzzing;
mod guards;
mod reject;
mod resume;
mod service;
mod sse;
mod streams;
mod validate;
#[cfg(feature = "websocket-server")]
mod websocket;

pub use config::{HttpConfig, SsePolling};
pub use resume::{EventFuture, EventStore, EventStoreError, InMemoryEventStore, StoredEvent};
pub use service::{BoxError, HttpBody, HttpService};
mod handlers;
use handlers::{health, mcp_delete, mcp_get, mcp_post, resource_metadata};
#[cfg(feature = "websocket-server")]
pub use websocket::WebSocketConfig;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ipnet::IpNet;
use parking_lot::Mutex;

use crate::headers;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::json;
use tokio_util::task::TaskTracker;
use turbomcp_core::codec::{Codec, DefaultCodec};
use turbomcp_core::{
    Extensions, JsonRpcMessage, McpRequest, ObservedHeaders, ProtocolVersion, SessionId, meta,
};
use turbomcp_service::spi::{
    SessionStreams, call_catching_panics, close_then_shut_down, ready_catching_panics,
};
use turbomcp_service::{
    AsyncRateLimiter, BudgetSlot, CancellationToken, HttpAuthenticator, KeyedBudget, McpService,
    NetworkFacts, Peer, ProtocolError, RateKey, ScopeChallenge, Serve, ServerHandle,
    SessionTerminator,
};

use config::{HostPolicy, OriginPolicy, RESOURCE_METADATA_PATH};
use guards::{
    PeerIp, accepts, check_host, check_origin, client_key, enforce_auth, enforce_rate_limit,
    expires_at, is_json, token_lapsed,
};
use reject::{
    body_read_rejection, deadline_passed, envelope_rejection, header_mismatch_rejection,
    insufficient_scope, invalid_frame_response, lapsed_token_rejection, method_not_allowed,
    method_not_allowed_with_allow, not_acceptable_rejection, protocol_error_response,
    response_on_stateless_wire_rejection, service_unavailable, session_header_rejection,
    session_not_found, session_required_rejection, sessions_need_an_owner, too_many_requests,
    unknown_event_rejection, unsupported_media_type_rejection, version_header_rejection,
};
use sse::{AbortOnDrop, Outlet, SSE_CHANNEL_CAPACITY, empty_stream, request_stream, sse_response};
use streams::StreamSlot;
use turbomcp_service::spi::{Admission, StreamGuard};
use validate::{
    declared_version, message_has_version, reject_duplicate_singleton_headers, request_id,
    validate_request_headers, version_header,
};

/// Peer process credentials (`SO_PEERCRED` on Linux, `LOCAL_PEERCRED` /
/// `LOCAL_PEERPID` on macOS/BSD) extracted from an accepted Unix domain socket
/// connection. Attached to each request's [`Extensions`] when serving over a
/// Unix domain socket.
#[cfg(unix)]
#[cfg_attr(docsrs, doc(cfg(unix)))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UnixPeerCredentials {
    /// Effective user ID of the connecting process.
    pub uid: u32,
    /// Effective group ID of the connecting process.
    pub gid: u32,
    /// Process ID of the connecting process, when reported by the OS.
    pub pid: Option<i32>,
}

#[cfg(unix)]
impl UnixPeerCredentials {
    /// Format as a stable `NetworkFacts::peer_address` identifier.
    pub(super) fn peer_address(self) -> String {
        match self.pid {
            Some(pid) => format!("unix:uid={}:gid={}:pid={pid}", self.uid, self.gid),
            None => format!("unix:uid={}:gid={}", self.uid, self.gid),
        }
    }
}

/// Request extension inserted by the Unix domain socket accept loop.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub(super) struct UnixConnectionInfo {
    pub(super) credentials: Option<UnixPeerCredentials>,
}

struct SessionEntry {
    tasks: TaskTracker,
    close: CancellationToken,
    last_activity: Instant,
    owner: Option<String>,
    /// True once registered by a successful `initialize` or `admit()`.
    /// Unregistered transient entries (e.g. forged ids without a terminator)
    /// are pruned as soon as their active calls end.
    registered: bool,
    active_calls: usize,
}

/// Per-session active call tracking, close signaling, and idle-timeout book-
/// keeping shared across HTTP handlers and the periodic idle sweeper.
#[derive(Clone, Default)]
pub(super) struct ActiveSessions {
    inner: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

/// Keeps a session's `active_calls` count incremented for the lifetime of an
/// in-flight request task and exposes the session's close token.
pub(super) struct SessionCallGuard {
    sessions: ActiveSessions,
    session: String,
    pub(super) close: CancellationToken,
}

impl Drop for SessionCallGuard {
    fn drop(&mut self) {
        self.sessions.leave_call(&self.session);
    }
}

impl ActiveSessions {
    /// Register a newly initialized stateful session.
    pub(super) fn register(&self, sid: &str, owner: Option<&str>) {
        let now = Instant::now();
        let mut map = self.inner.lock();
        let entry = map.entry(sid.to_owned()).or_insert_with(|| SessionEntry {
            tasks: TaskTracker::new(),
            close: CancellationToken::new(),
            last_activity: now,
            owner: owner.map(str::to_owned),
            registered: true,
            active_calls: 0,
        });
        entry.registered = true;
        entry.last_activity = now;
        if let Some(owner) = owner {
            entry.owner = Some(owner.to_owned());
        }
    }

    /// Record valid activity on an admitted session.
    pub(super) fn touch(&self, sid: &str, owner: Option<&str>) {
        self.register(sid, owner);
    }

    /// Enter an in-flight call on `sid`, returning a guard that decrements the
    /// active count on drop and carries the session's close token.
    pub(super) fn enter_call(&self, sid: &str) -> SessionCallGuard {
        let now = Instant::now();
        let close = {
            let mut map = self.inner.lock();
            let entry = map.entry(sid.to_owned()).or_insert_with(|| SessionEntry {
                tasks: TaskTracker::new(),
                close: CancellationToken::new(),
                last_activity: now,
                owner: None,
                registered: false,
                active_calls: 0,
            });
            entry.active_calls += 1;
            entry.last_activity = now;
            entry.close.clone()
        };
        SessionCallGuard {
            sessions: self.clone(),
            session: sid.to_owned(),
            close,
        }
    }

    fn leave_call(&self, sid: &str) {
        let mut map = self.inner.lock();
        let remove = match map.get_mut(sid) {
            Some(entry) => {
                entry.active_calls = entry.active_calls.saturating_sub(1);
                entry.last_activity = Instant::now();
                !entry.registered && entry.active_calls == 0
            }
            None => false,
        };
        if remove {
            map.remove(sid);
        }
    }

    /// The per-session [`TaskTracker`], if tracked.
    pub(super) fn tracker(&self, sid: &str) -> Option<TaskTracker> {
        self.inner.lock().get(sid).map(|e| e.tasks.clone())
    }

    /// The per-session close [`CancellationToken`], if tracked.
    pub(super) fn close_token(&self, sid: &str) -> Option<CancellationToken> {
        self.inner.lock().get(sid).map(|e| e.close.clone())
    }

    /// Cancel and remove `sid`, returning its [`TaskTracker`] so `DELETE` can
    /// await in-flight handlers before answering `204`.
    pub(super) fn terminate(&self, sid: &str) -> Option<TaskTracker> {
        let entry = self.inner.lock().remove(sid)?;
        entry.close.cancel();
        Some(entry.tasks)
    }

    /// Remove and return every idle session whose `last_activity` is older
    /// than `idle_timeout` and has no currently running calls.
    fn take_expired(
        &self,
        idle_timeout: Duration,
    ) -> Vec<(String, Option<String>, CancellationToken, TaskTracker)> {
        let now = Instant::now();
        let mut map = self.inner.lock();
        let expired_ids: Vec<String> = map
            .iter()
            .filter(|(_, entry)| {
                entry.active_calls == 0 && now.duration_since(entry.last_activity) >= idle_timeout
            })
            .map(|(sid, _)| sid.clone())
            .collect();
        let mut out = Vec::with_capacity(expired_ids.len());
        for sid in expired_ids {
            if let Some(entry) = map.remove(&sid) {
                entry.close.cancel();
                out.push((sid, entry.owner, entry.close, entry.tasks));
            }
        }
        out
    }
}

/// The listener failed to bind or to accept: the boundary error every
/// transport's `serve` returns.
fn io_error(e: std::io::Error) -> ProtocolError {
    ProtocolError::Transport(format!("http: {e}"))
}

/// Per-request shared state: the service to dispatch into, the codec, the
/// Origin policy, and the optional resource-server authenticator.
///
/// One `Arc`, so each of the clones axum makes for every request is one
/// reference count. Cloning the fields instead took a lock on every request
/// (the shutdown token's clone and drop do) plus a reference count per
/// field, all on state every request shares, and a busy endpoint queued on
/// that lock.
struct HttpState<S>(Arc<HttpShared<S>>);

impl<S> Clone for HttpState<S> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<S> std::ops::Deref for HttpState<S> {
    type Target = HttpShared<S>;

    fn deref(&self) -> &HttpShared<S> {
        &self.0
    }
}

/// What [`HttpState`] shares.
struct HttpShared<S> {
    service: S,
    codec: DefaultCodec,
    origins: OriginPolicy,
    hosts: HostPolicy,
    sse_keepalive: Duration,
    sse_upgrade_after: Duration,
    authenticator: Option<Arc<dyn HttpAuthenticator>>,
    rate_limiter: Option<Arc<dyn AsyncRateLimiter>>,
    session_terminator: Option<Arc<dyn SessionTerminator>>,
    trusted_proxies: Arc<[IpNet]>,
    /// This endpoint's stateful sessions' `GET` streams, attached to every
    /// request so the dispatcher can reach a session's current stream.
    streams: SessionStreams,
    /// The revisions this endpoint serves, for the `MCP-Protocol-Version`
    /// check and the `supported` list its rejection carries.
    supported_versions: Arc<[ProtocolVersion]>,
    /// The configured shutdown token; long-lived streams end when it fires
    /// (for listen streams, the RC's server-side subscription close).
    shutdown: CancellationToken,
    /// What open long-lived streams may hold.
    stream_budget: KeyedBudget<RateKey>,
    /// The request admission pool: every request's place, and each caller's
    /// share of it.
    request_budget: KeyedBudget<RateKey>,
    /// Every request's call, each on a task of its own; graceful shutdown
    /// waits for them.
    calls: TaskTracker,
    /// Where resumable streams' events are kept, when configured.
    event_store: Option<Arc<dyn resume::EventStore>>,
    /// The resumable streams whose calls are still running.
    resumable: resume::ResumableStreams,
    /// Per-session active call trackers, close tokens, and idle timestamps.
    sessions: ActiveSessions,
    /// Grace window `DELETE` waits for a session's in-flight calls to finish.
    session_close_grace: Duration,
    /// Server-initiated polling of resumable streams, if on.
    sse_polling: Option<SsePolling>,
    /// How long a detached resumable `GET` stream waits to be resumed.
    detached_stream_ttl: Duration,
    /// What resumable `GET` streams with no connection attached may hold
    /// while they wait to be resumed.
    detached_budget: KeyedBudget<RateKey>,
    /// Maximum POST request body bytes, enforced *after* auth and rate limits.
    max_body_bytes: usize,
}

impl<S> HttpShared<S> {
    /// Whether this endpoint serves the revision a `MCP-Protocol-Version`
    /// header names.
    fn serves(&self, version: &str) -> bool {
        let requested = ProtocolVersion::from_wire(version);
        self.supported_versions.contains(&requested)
    }

    /// Whether this endpoint serves any revision with sessions. One that
    /// serves only `2026-07-28` has no `GET` stream and nothing to `DELETE`.
    fn serves_sessions(&self) -> bool {
        self.supported_versions
            .iter()
            .any(ProtocolVersion::is_stateful)
    }

    /// The `400` for a `MCP-Protocol-Version` this endpoint does not serve, on
    /// the verbs that carry no JSON-RPC id to name.
    ///
    /// The rule is "all subsequent requests", not "all POSTs": a `GET` opening
    /// the session's stream and a `DELETE` ending it are requests too, and a
    /// header naming a version the server never agreed to is as wrong there.
    fn reject_version_header(&self, headers: &HeaderMap) -> Option<Response> {
        let version = match version_header(headers) {
            Ok(version) => version?,
            Err(invalid) => {
                return Some(version_header_rejection(
                    None,
                    invalid,
                    &self.supported_versions,
                ));
            }
        };
        (!self.serves(version))
            .then(|| version_header_rejection(None, version, &self.supported_versions))
    }
}

/// The configured endpoint for `server` as an [`HttpService`], without
/// binding a socket: the unit of composition (mount it in an app of your
/// own), and the seam tests drive with `tower::ServiceExt::oneshot`.
///
/// `server` is usually a `turbomcp-server` `Server` (or a builder's
/// `.layer(…)`), which brings its supported revisions and its `DELETE`
/// handler. A bare service works too and brings neither.
///
/// When you serve this yourself, shut it down with
/// [`HttpService::shutdown`], as [`Http`] does for its own listener.
pub fn service<H: ServerHandle>(server: H, config: HttpConfig) -> HttpService {
    let closing = service::Closing::new(server.clone(), &config);
    HttpService::new(router(server, config), closing)
}

/// The axum [`Router`] [`service`] wraps and the listener serves.
fn router<H: ServerHandle>(server: H, config: HttpConfig) -> Router {
    let state = HttpState::new(&server, &config);
    routes(server, state, &config)
}

impl<S> HttpState<S> {
    /// What every request on the endpoint for `server`, configured by
    /// `config`, shares.
    fn new<H: ServerHandle<Service = S>>(server: &H, config: &HttpConfig) -> Self {
        // The server's own set, never one the endpoint narrows: an endpoint
        // that refused a revision its dispatcher still negotiated handed a
        // legacy client a session every later request was refused on.
        let supported_versions = server.supported_versions();
        let session_terminator = config
            .session_terminator
            .clone()
            .or_else(|| server.session_terminator());
        Self(Arc::new(HttpShared {
            service: server.service(),
            codec: DefaultCodec,
            origins: config.origins.clone(),
            hosts: config.hosts.clone(),
            sse_keepalive: config.sse_keepalive,
            sse_upgrade_after: config.sse_upgrade_after,
            authenticator: config.authenticator.clone(),
            rate_limiter: config.rate_limiter.clone(),
            session_terminator,
            trusted_proxies: config.trusted_proxies.clone().into(),
            streams: SessionStreams::new(),
            supported_versions: supported_versions.into(),
            shutdown: config.shutdown.clone(),
            stream_budget: KeyedBudget::new(config.max_streams, config.max_streams_per_client),
            request_budget: KeyedBudget::new(
                config.max_concurrent_requests,
                config.max_in_flight_per_client,
            ),
            calls: config.calls.clone(),
            event_store: config.event_store.clone(),
            resumable: resume::ResumableStreams::default(),
            sessions: ActiveSessions::default(),
            session_close_grace: config.session_close_grace,
            sse_polling: config.sse_polling,
            detached_stream_ttl: config.detached_stream_ttl,
            detached_budget: KeyedBudget::new(
                config.max_detached_streams,
                config.max_streams_per_client,
            ),
            max_body_bytes: config.max_body_bytes,
        }))
    }
}

/// The endpoint's routes for `server`, sharing `state`.
fn routes<H: ServerHandle>(server: H, state: HttpState<H::Service>, config: &HttpConfig) -> Router {
    let server_info = server.server_info();
    let supported_for_card = Arc::clone(&state.supported_versions);
    let request_budget = state.request_budget.clone();
    let request_timeout = config.request_timeout;
    let ip_rate_limiter = config.ip_rate_limiter.clone();
    let health_path = config.health_path.clone();
    let gate_proxies: Arc<[IpNet]> = config.trusted_proxies.clone().into();
    let mut app = Router::new().route(
        &config.path,
        post(mcp_post::<H::Service>)
            .get(mcp_get::<H::Service>)
            .delete(mcp_delete::<H::Service>),
    );
    // RFC 9728 Protected Resource Metadata is public (no auth) discovery, at
    // the root and at the location RFC 9728 §3.1 derives for this endpoint
    // (the resource's path inserted after the well-known segment), which is
    // where a correctly configured `resource_metadata` challenge URL points
    // and where MCP clients look first.
    if config.authenticator.is_some() {
        app = app.route(
            RESOURCE_METADATA_PATH,
            axum::routing::get(resource_metadata::<H::Service>),
        );
        let path_inserted = format!("{RESOURCE_METADATA_PATH}{}", config.path);
        if path_inserted != RESOURCE_METADATA_PATH {
            app = app.route(
                &path_inserted,
                axum::routing::get(resource_metadata::<H::Service>),
            );
        }
    }
    if let Some(path) = &config.health_path {
        app = app.route(path, axum::routing::get(health::<H::Service>));
    }
    #[cfg_attr(not(feature = "websocket-server"), allow(unused_mut))]
    let mut app = app.with_state(state.clone());
    #[cfg(feature = "websocket-server")]
    if let Some(ws) = &config.websocket {
        app = app.merge(websocket::routes(server, state, config, ws));
    }
    #[cfg(not(feature = "websocket-server"))]
    drop((server, state));
    let app = match config.origins.cors_layer() {
        Some(cors) => app.layer(cors),
        None => app,
    };
    // Outside the endpoint's CORS policy (a card is for every origin), inside
    // the per-IP gate and the admission pool.
    let app = match card_routes(server_info.as_ref(), &supported_for_card, config) {
        Some(card) => app.merge(card),
        None => app,
    };
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let request_budget = request_budget.clone();
            let ip_rate_limiter = ip_rate_limiter.clone();
            let health_path = health_path.clone();
            let gate_proxies = Arc::clone(&gate_proxies);
            async move {
                // The per-IP gate runs first, before the body is read or a
                // token verified: it is what makes a flood cheap to refuse.
                // The liveness/readiness health endpoint bypasses both per-IP
                // rate limiting and the admission concurrency semaphore so
                // orchestrator liveness probes still succeed under load.
                let is_health = health_path.as_deref() == Some(request.uri().path());
                if is_health {
                    return next.run(request).await;
                }
                if let Some(limiter) = &ip_rate_limiter {
                    let (parts, body) = request.into_parts();
                    let key = PeerIp::from_parts(&parts)
                        .client_ip(&gate_proxies)
                        .map_or(RateKey::Global, RateKey::client);
                    if let Err(retry_after) = limiter.charge(&key).await {
                        return too_many_requests(retry_after);
                    }
                    let request = axum::extract::Request::from_parts(parts, body);
                    admit(request_budget, request_timeout, request, next).await
                } else {
                    admit(request_budget, request_timeout, request, next).await
                }
            }
        },
    ))
}

/// The Server Card's routes, when one is configured and survives
/// derivation (a card whose server leaves a required field empty is refused,
/// loudly, rather than served invalid).
fn card_routes(
    info: Option<&turbomcp_core::Implementation>,
    versions: &[ProtocolVersion],
    config: &HttpConfig,
) -> Option<Router> {
    let card = config.server_card.clone()?;
    match card::Card::build(card, info, versions, config.hosts.clone()) {
        Ok(card) => Some(card::routes(card, &config.path)),
        Err(e) => {
            tracing::error!(error = %e, "not serving the Server Card");
            None
        }
    }
}

/// The admission pool: a permit per in-flight request, held until its body
/// has been streamed out, unless the handler hands it back because the
/// response is a long-lived stream with a slot of its own (see
/// [`Admission`]).
async fn admit(
    request_budget: KeyedBudget<RateKey>,
    request_timeout: Duration,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let permit = match request_budget.try_acquire_global() {
        Ok(Some(permit)) => permit,
        // The request budget always has a global half; a per-key-only one
        // here would be a construction bug.
        Ok(None) | Err(_) => {
            return service_unavailable("too many requests in flight on this endpoint");
        }
    };
    let slot = Admission::new(permit);
    request.extensions_mut().insert(slot.clone());
    let response = match tokio::time::timeout(request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => return deadline_passed(),
    };
    response.map(|body| body::Holding::body(body, slot))
}

/// Streamable HTTP on a socket, as a target for `ServerBuilder::serve`:
/// `server.serve(Http::bind(addr).with_config(HttpConfig::new()))`.
#[derive(Debug)]
pub struct Http {
    listen: Listen,
    config: HttpConfig,
}

#[derive(Debug)]
enum Listen {
    Addr(SocketAddr),
    Listener(tokio::net::TcpListener),
    #[cfg(unix)]
    UnixPath(std::path::PathBuf),
    #[cfg(unix)]
    UnixListener(tokio::net::UnixListener),
}

impl Http {
    /// Bind `addr` when serving starts.
    #[must_use]
    pub fn bind(addr: SocketAddr) -> Self {
        Self {
            listen: Listen::Addr(addr),
            config: HttpConfig::default(),
        }
    }

    /// Serve on a listener that is already bound (port `0` in tests, a socket
    /// handed over by a supervisor).
    #[must_use]
    pub fn listener(listener: tokio::net::TcpListener) -> Self {
        Self {
            listen: Listen::Listener(listener),
            config: HttpConfig::default(),
        }
    }

    /// Bind a Unix domain socket at `path` with `config` (`0600` default
    /// permissions, stale-socket check, and peer credential extraction).
    ///
    /// On Linux, `path` may also name an abstract namespace socket prefixed
    /// with `@` (for example `"@turbomcp-agent"`).
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    #[must_use]
    pub fn bind_unix(path: impl Into<std::path::PathBuf>, config: HttpConfig) -> Self {
        Self {
            listen: Listen::UnixPath(path.into()),
            config,
        }
    }

    /// Serve on an already-bound [`tokio::net::UnixListener`] with `config`.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    #[must_use]
    pub fn unix_listener(listener: tokio::net::UnixListener, config: HttpConfig) -> Self {
        Self {
            listen: Listen::UnixListener(listener),
            config,
        }
    }

    /// Serve by `config`.
    #[must_use]
    pub fn with_config(mut self, config: HttpConfig) -> Self {
        self.config = config;
        self
    }
}

/// Guard against serving unauthenticated on a non-loopback network address
/// unless the operator explicitly opted in.
fn check_non_loopback_auth(addr: SocketAddr, config: &HttpConfig) -> Result<(), ProtocolError> {
    if !addr.ip().is_loopback() && config.authenticator.is_none() {
        if !config.allow_unauthenticated_remote {
            return Err(ProtocolError::Transport(format!(
                "refusing to serve non-loopback address {addr} without an authenticator; \
                 configure HttpConfig::with_authenticator(...) or opt in explicitly with \
                 HttpConfig::with_unauthenticated_remote_allowed(true)"
            )));
        }
        tracing::warn!(
            %addr,
            "serving non-loopback MCP endpoint with no authentication"
        );
    }
    Ok(())
}

impl Serve for Http {
    async fn serve<H: ServerHandle>(self, server: H) -> Result<(), ProtocolError> {
        match self.listen {
            Listen::Addr(addr) => {
                check_non_loopback_auth(addr, &self.config)?;
                let listener = tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(io_error)?;
                serve_listener(listener, server, self.config).await
            }
            Listen::Listener(listener) => serve_listener(listener, server, self.config).await,
            #[cfg(unix)]
            Listen::UnixPath(path) => {
                let (listener, cleanup) = bind_unix_socket(&path, self.config.unix_socket_mode)?;
                let result = serve_unix_listener(listener, server, self.config).await;
                drop(cleanup);
                result
            }
            #[cfg(unix)]
            Listen::UnixListener(listener) => {
                serve_unix_listener(listener, server, self.config).await
            }
        }
    }
}

/// Remove a bound filesystem Unix socket path when the server exits.
#[cfg(unix)]
struct UnlinkOnDrop(Option<std::path::PathBuf>);

#[cfg(unix)]
impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Bind a Unix domain socket at `path`, rejecting active sockets and non-socket
/// files, removing stale socket files, and applying `mode` (default `0600`).
#[cfg(unix)]
fn bind_unix_socket(
    path: &std::path::Path,
    mode: u32,
) -> Result<(tokio::net::UnixListener, UnlinkOnDrop), ProtocolError> {
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

    #[cfg(target_os = "linux")]
    if let Some(name) = path.to_str().and_then(|s| s.strip_prefix('@')) {
        use std::os::linux::net::SocketAddrExt as _;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(io_error)?;
        let std_listener = std::os::unix::net::UnixListener::bind_addr(&addr).map_err(io_error)?;
        std_listener.set_nonblocking(true).map_err(io_error)?;
        let listener = tokio::net::UnixListener::from_std(std_listener).map_err(io_error)?;
        return Ok((listener, UnlinkOnDrop(None)));
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io_error(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("refusing to replace non-socket path `{}`", path.display()),
                )));
            }
            // Probe whether a live server is currently accepting on the socket.
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(io_error(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!(
                            "unix socket `{}` is already in use by a live server",
                            path.display()
                        ),
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(io_error(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        format!(
                            "unix socket `{}` exists and is not accessible ({e})",
                            path.display()
                        ),
                    )));
                }
                Err(_) => {
                    // Stale socket left behind after a crash: safe to unlink.
                    std::fs::remove_file(path).map_err(io_error)?;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(e)),
    }

    let listener = tokio::net::UnixListener::bind(path).map_err(io_error)?;
    let cleanup = UnlinkOnDrop(Some(path.to_path_buf()));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(io_error)?;
    Ok((listener, cleanup))
}

/// Periodically sweep idle sessions, closing their streams, resumable stores,
/// and dispatcher state until `shutdown` fires.
async fn run_idle_session_sweep<S>(
    state: HttpState<S>,
    idle_timeout: Duration,
    interval: Duration,
    shutdown: CancellationToken,
) {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick at t=0.
    tick.tick().await;
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = tick.tick() => {}
        }
        let expired = state.sessions.take_expired(idle_timeout);
        for (sid, owner, close, tasks) in expired {
            close.cancel();
            state.streams.close(&sid);
            state
                .resumable
                .terminate_session(&sid, state.event_store.as_deref())
                .await;
            if let Some(terminator) = &state.session_terminator
                && let Err(e) = terminator
                    .terminate(&SessionId::new(sid.as_str()), owner.as_deref())
                    .await
            {
                tracing::warn!(
                    session = %sid,
                    error = %e,
                    "idle session sweep failed to terminate session"
                );
            }
            tasks.close();
        }
    }
}

/// Spawn the periodic idle-session sweeper task when configured and the server
/// supports stateful sessions.
fn spawn_idle_sweeper<S: Send + Sync + 'static>(
    state: &HttpState<S>,
    config: &HttpConfig,
    shutdown: &CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let idle_timeout = config.session_idle_timeout?;
    if !state.serves_sessions() {
        return None;
    }
    let interval = config.session_sweep_interval.unwrap_or_else(|| {
        (idle_timeout / 4).clamp(Duration::from_secs(5), Duration::from_secs(60))
    });
    let state = state.clone();
    let shutdown = shutdown.clone();
    Some(tokio::spawn(run_idle_session_sweep(
        state,
        idle_timeout,
        interval,
        shutdown,
    )))
}

/// When the shutdown token fires, live `subscriptions/listen` requests get
/// their closing responses first; only then does the endpoint stop accepting
/// and start draining, with the listen streams still open to carry them.
///
/// The drain timeout bounds the whole shutdown, counted from when the token
/// fires: each phase (closing the listen streams, draining connections,
/// waiting for calls and WebSocket connections) gets what the ones before it
/// left. Each used to get the full timeout, so a shutdown could take four
/// times as long as configured and outlive an orchestrator's grace period.
async fn serve_listener<H: ServerHandle>(
    listener: tokio::net::TcpListener,
    server: H,
    mut config: HttpConfig,
) -> Result<(), ProtocolError> {
    if let Ok(addr) = listener.local_addr() {
        check_non_loopback_auth(addr, &config)?;
        // Loopback listeners default to a loopback Host allowlist against
        // DNS-rebinding attacks unless the operator explicitly pinned hosts or
        // opted out via `with_any_host_allowed()`.
        if addr.ip().is_loopback() && matches!(config.hosts, HostPolicy::Default) {
            config.hosts = HostPolicy::Allowlist(vec![
                "localhost".to_owned(),
                "127.0.0.1".to_owned(),
                "[::1]".to_owned(),
            ]);
        }
        tracing::info!(%addr, "turbomcp http transport listening");
    }
    let requested = config.shutdown.clone();
    let deadline = Deadline::new(config.shutdown_timeout);
    let (shutdown, closing) =
        close_then_shut_down(&server, requested.clone(), config.shutdown_timeout, None);
    config.shutdown = shutdown.clone();
    let remaining = Remaining::of(&config);
    let limits = Limits {
        connections: config.max_connections,
        connections_per_ip: config.max_connections_per_ip,
        trusted_proxies: config.trusted_proxies.clone().into(),
        header_read_timeout: config.header_read_timeout,
    };
    let state = HttpState::new(&server, &config);
    let sweeper = spawn_idle_sweeper(&state, &config, &shutdown);
    let app = routes(server, state, &config);
    let accepting = accept(listener, app, limits, shutdown.clone(), deadline.clone());
    // The clock starts when shutdown is asked for, not when the listen
    // streams have closed.
    let started = async {
        requested.cancelled().await;
        deadline.at();
        std::future::pending::<()>().await;
    };
    tokio::pin!(accepting);
    tokio::pin!(closing);
    tokio::pin!(started);
    tokio::select! {
        result = &mut accepting => result.map_err(io_error)?,
        () = &mut closing => unreachable!("the close task never completes"),
        () = &mut started => unreachable!("the clock never completes"),
    }
    shutdown.cancel();
    if let Some(handle) = sweeper {
        let _ = tokio::time::timeout_at(deadline.at(), handle).await;
    }
    remaining.finish_by(deadline.at()).await;
    Ok(())
}

/// Serve `server` over an accepted Unix domain socket listener, reusing the
/// same hyper H1/H2 accept loop, connection budget, idle session sweeper, and
/// graceful shutdown machinery as TCP listeners.
#[cfg(unix)]
async fn serve_unix_listener<H: ServerHandle>(
    listener: tokio::net::UnixListener,
    server: H,
    mut config: HttpConfig,
) -> Result<(), ProtocolError> {
    if matches!(config.hosts, HostPolicy::Default) {
        config.hosts = HostPolicy::Allowlist(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "[::1]".to_owned(),
        ]);
    }
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(?addr, "turbomcp http unix transport listening");
    }
    let requested = config.shutdown.clone();
    let deadline = Deadline::new(config.shutdown_timeout);
    let (shutdown, closing) =
        close_then_shut_down(&server, requested.clone(), config.shutdown_timeout, None);
    config.shutdown = shutdown.clone();
    let remaining = Remaining::of(&config);
    let limits = Limits {
        connections: config.max_connections,
        connections_per_ip: config.max_connections_per_ip,
        trusted_proxies: config.trusted_proxies.clone().into(),
        header_read_timeout: config.header_read_timeout,
    };
    let state = HttpState::new(&server, &config);
    let sweeper = spawn_idle_sweeper(&state, &config, &shutdown);
    let app = routes(server, state, &config);
    let accepting = accept_unix(listener, app, limits, shutdown.clone(), deadline.clone());
    let started = async {
        requested.cancelled().await;
        deadline.at();
        std::future::pending::<()>().await;
    };
    tokio::pin!(accepting);
    tokio::pin!(closing);
    tokio::pin!(started);
    tokio::select! {
        result = &mut accepting => result.map_err(io_error)?,
        () = &mut closing => unreachable!("the close task never completes"),
        () = &mut started => unreachable!("the clock never completes"),
    }
    shutdown.cancel();
    if let Some(handle) = sweeper {
        let _ = tokio::time::timeout_at(deadline.at(), handle).await;
    }
    remaining.finish_by(deadline.at()).await;
    Ok(())
}

/// When a shutdown's drain ends: its timeout after the shutdown began,
/// fixed by whichever phase asks first.
#[derive(Clone)]
struct Deadline {
    drain: Duration,
    at: Arc<std::sync::OnceLock<tokio::time::Instant>>,
}

impl Deadline {
    fn new(drain: Duration) -> Self {
        Self {
            drain,
            at: Arc::default(),
        }
    }

    /// The deadline, fixed now if nothing has asked yet.
    fn at(&self) -> tokio::time::Instant {
        *self
            .at
            .get_or_init(|| tokio::time::Instant::now() + self.drain)
    }
}

/// What an endpoint waits for at shutdown beyond its connections: calls that
/// outlived their responses (a session's call runs on after its client goes)
/// and upgraded WebSocket connections, which axum hands off and stops
/// tracking.
#[derive(Clone)]
struct Remaining {
    calls: TaskTracker,
    #[cfg(feature = "websocket-server")]
    websocket: Option<websocket::WebSocketConfig>,
}

impl Remaining {
    fn of(config: &HttpConfig) -> Self {
        Self {
            calls: config.calls.clone(),
            #[cfg(feature = "websocket-server")]
            websocket: config.websocket.clone(),
        }
    }

    /// Wait for them, until `deadline` at the latest.
    async fn finish_by(&self, deadline: tokio::time::Instant) {
        self.calls.close();
        if tokio::time::timeout_at(deadline, self.calls.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                running = self.calls.len(),
                "requests still running at the end of the shutdown deadline"
            );
        }
        #[cfg(feature = "websocket-server")]
        if let Some(websocket) = &self.websocket {
            websocket.drained_by(deadline).await;
        }
    }
}

/// What the accept loop enforces before a request exists.
struct Limits {
    connections: usize,
    connections_per_ip: usize,
    trusted_proxies: Arc<[IpNet]>,
    header_read_timeout: std::time::Duration,
}

/// Open connections per client, each counted until it closes, under the same
/// [`KeyedBudget`] the endpoint's streams and requests use.
///
/// A client is its address as every per-client limit counts it
/// ([`RateKey::client`]: an IPv6 address by its `/64`, which one host can
/// rotate through). A trusted proxy is no one client: its connections carry
/// every client behind it, whose fairness the request limits keep, by the
/// address it forwards. Counting it as one capped the whole server at the
/// per-IP limit, with the proxy dropping the rest.
#[derive(Clone)]
struct ConnectionBudget {
    budget: KeyedBudget<RateKey>,
    trusted_proxies: Arc<[IpNet]>,
}

impl ConnectionBudget {
    fn new(global: usize, per_client: usize, trusted_proxies: Arc<[IpNet]>) -> Self {
        Self {
            budget: KeyedBudget::new(global, per_client),
            trusted_proxies,
        }
    }

    /// The endpoint-wide place, waited for before accepting.
    async fn acquire_global(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.budget.acquire_global().await
    }

    /// A place for one more connection from `peer`, or `None` when its
    /// client already has its share. A trusted proxy holds only the global
    /// place.
    fn admit(
        &self,
        peer: std::net::IpAddr,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Option<BudgetSlot<RateKey>> {
        let peer = peer.to_canonical();
        let client = if self.trusted_proxies.iter().any(|net| net.contains(&peer)) {
            RateKey::Global
        } else {
            RateKey::client(peer)
        };
        self.budget.admit_with_global(client, permit).ok()
    }

    #[cfg(test)]
    fn try_admit(&self, peer: std::net::IpAddr) -> Option<BudgetSlot<RateKey>> {
        let permit = self.budget.try_acquire_global().ok()?;
        self.admit(peer, permit)
    }
}

/// HTTP/2 cleartext connection preface sniffed by `auto::Builder` before
/// delegating to `http1` or `http2`.
const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// A stream wrapper that yields a small sniffed prefix before delegating to the
/// underlying `AsyncRead` / `AsyncWrite` stream (zero heap allocation, safe).
struct PrefixedStream<S> {
    prefix: [u8; 24],
    pos: usize,
    len: usize,
    inner: S,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.len {
            let n = (self.len - self.pos).min(buf.remaining());
            let end = self.pos + n;
            buf.put_slice(&self.prefix[self.pos..end]);
            self.pos = end;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// How often an HTTP/2 connection pings its peer. One that doesn't answer
/// within hyper's keep-alive timeout (20 s) is closed: a peer that vanished
/// mid-stream otherwise held its connection until TCP gave up, which takes
/// many minutes.
const H2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// How many requests a connection has open, each counted until its response
/// has been sent.
struct Activity(Arc<tokio::sync::watch::Sender<usize>>);

impl Clone for Activity {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// One open request's place in its connection's [`Activity`].
struct Active(Arc<tokio::sync::watch::Sender<usize>>);

impl Activity {
    /// A connection with nothing open, and how to watch its count.
    fn new() -> (Self, tokio::sync::watch::Receiver<usize>) {
        let (count, open) = tokio::sync::watch::channel(0);
        (Self(Arc::new(count)), open)
    }

    /// Count one more request open until the returned guard drops.
    fn enter(&self) -> Active {
        self.0.send_modify(|open| *open += 1);
        Active(Arc::clone(&self.0))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.send_modify(|open| *open = open.saturating_sub(1));
    }
}

/// Resolves once the connection `open` counts has had no request open for
/// `after` in a row.
async fn idle_for(mut open: tokio::sync::watch::Receiver<usize>, after: Duration) {
    loop {
        if open.wait_for(|open| *open == 0).await.is_err() {
            // The connection's service is gone, and the connection with it.
            return std::future::pending().await;
        }
        match tokio::time::timeout(after, open.changed()).await {
            Err(_idle) => return,
            Ok(Ok(())) => {}
            Ok(Err(_)) => return std::future::pending().await,
        }
    }
}

/// Serve `app` on `listener` until `shutdown`, then let open connections
/// finish their requests until the `drain` deadline.
///
/// `axum::serve` gives no header-read timeout (hyper's is inert without a
/// timer) and no connection cap, and every request limit acts only once a
/// request has been parsed: a peer opening connections it never uses, or
/// sending headers a byte at a time, held descriptors and memory without
/// bound. This is the same loop with both: at the cap it stops accepting
/// until a connection closes, and hyper closes one that takes longer than
/// the timeout to send headers (which also bounds an idle keep-alive).
///
/// HTTP/2 has no header timeout in hyper, and no idle timeout: a peer that
/// sent the preface and its settings, then nothing, held its connection
/// forever. An HTTP/2 connection with no request open for the header
/// timeout is closed with `GOAWAY`, and one whose peer stops answering
/// pings is closed too.
/// Per-connection lifecycle parameters passed to [`serve_hyper_connection`].
struct ConnectionContext {
    open: tokio::sync::watch::Receiver<usize>,
    shutdown: CancellationToken,
    header_read_timeout: Duration,
    connection_slot: BudgetSlot<RateKey>,
    peer_label: String,
}

/// Serve a single accepted byte stream (TCP or Unix domain socket) with the
/// shared HTTP/1.1 + HTTP/2 auto-detection, header-read timeout, HTTP/2 idle
/// GOAWAY, and graceful shutdown logic.
async fn serve_hyper_connection<IO, Svc>(
    mut stream: IO,
    service: Svc,
    http: hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor>,
    ctx: ConnectionContext,
) where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    Svc: tower::Service<
            axum::http::Request<hyper::body::Incoming>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        > + Clone
        + Send
        + 'static,
    Svc::Future: Send + 'static,
{
    use hyper_util::rt::TokioIo;
    use tokio::io::AsyncReadExt as _;

    let ConnectionContext {
        open,
        shutdown,
        header_read_timeout,
        connection_slot,
        peer_label,
    } = ctx;
    let _connection_slot = connection_slot;
    // `auto::Builder` buffers/reads the 24-byte HTTP/2 cleartext preface
    // before handing off to `http1` (where `header_read_timeout` lives).
    // Bound the protocol-detection phase here so a 0-byte or partial-preface
    // peer cannot hang the socket indefinitely.
    let mut prefix = [0u8; H2_PREFACE.len()];
    let mut filled = 0usize;
    let deadline = tokio::time::Instant::now() + header_read_timeout;
    while filled < prefix.len() {
        let read = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            res = tokio::time::timeout_at(deadline, stream.read(&mut prefix[filled..])) => res,
        };
        match read {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => {
                filled += n;
                if !H2_PREFACE.starts_with(&prefix[..filled]) {
                    break;
                }
            }
        }
    }
    let h2 = &prefix[..filled] == H2_PREFACE;
    let prefixed = PrefixedStream {
        prefix,
        pos: 0,
        len: filled,
        inner: stream,
    };
    let connection = http.serve_connection_with_upgrades(
        TokioIo::new(prefixed),
        hyper_util::service::TowerToHyperService::new(service),
    );
    tokio::pin!(connection);
    // HTTP/1 bounds an idle connection with its header timeout.
    let idle = async {
        if h2 {
            idle_for(open, header_read_timeout).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    let served = tokio::select! {
        served = connection.as_mut() => served,
        () = shutdown.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
        () = idle => {
            tracing::debug!(peer = %peer_label, "idle HTTP/2 connection; closing");
            connection.as_mut().graceful_shutdown();
            // `GOAWAY` waits for the peer to acknowledge a ping, which
            // an idle peer may never do: it gets one more timeout.
            match tokio::time::timeout(header_read_timeout, connection).await {
                Ok(served) => served,
                Err(_) => return,
            }
        }
    };
    if let Err(e) = served {
        tracing::debug!(error = %e, "connection ended with an error");
    }
}

fn auto_http_builder(
    header_read_timeout: Duration,
) -> hyper_util::server::conn::auto::Builder<hyper_util::rt::TokioExecutor> {
    use hyper_util::rt::{TokioExecutor, TokioTimer};
    // Auto HTTP/1.1 + HTTP/2: browsers and HTTP/2 clients multiplex SSE,
    // `subscriptions/listen`, and POSTs over one connection without hitting
    // HTTP/1.1's 6-connection per-origin cap.
    let mut http = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(header_read_timeout);
    http.http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(H2_KEEPALIVE_INTERVAL));
    http
}

async fn accept(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: Limits,
    shutdown: CancellationToken,
    drain: Deadline,
) -> std::io::Result<()> {
    use tower::ServiceExt as _;

    let connections_budget = ConnectionBudget::new(
        limits.connections,
        limits.connections_per_ip,
        Arc::clone(&limits.trusted_proxies),
    );
    let connections = TaskTracker::new();
    let http = auto_http_builder(limits.header_read_timeout);
    loop {
        let global = tokio::select! {
            global = connections_budget.acquire_global() => global,
            () = shutdown.cancelled() => break,
        };
        let (tcp, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // A connection reset before it was accepted is that
                    // connection's problem. Anything else (out of descriptors)
                    // is the process's: back off rather than spin on it.
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                    ) {
                        tracing::error!(error = %e, "accept failed; retrying in 1s");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            () = shutdown.cancelled() => break,
        };
        let Some(connection_slot) = connections_budget.admit(peer.ip(), global) else {
            tracing::debug!(%peer, limit = limits.connections_per_ip, "per-IP connection cap reached; closing");
            drop(tcp);
            continue;
        };
        // Small SSE events shouldn't wait on Nagle's algorithm.
        if let Err(e) = tcp.set_nodelay(true) {
            tracing::debug!(error = %e, "could not set TCP_NODELAY");
        }
        // `ConnectInfo`, so the rate limiter can key anonymous requests on
        // the peer address. Each request counts as open on its connection
        // until its response has been sent.
        let (activity, open) = Activity::new();
        let app = app.clone();
        let service = tower::service_fn(
            move |mut request: axum::http::Request<hyper::body::Incoming>| {
                request
                    .extensions_mut()
                    .insert(axum::extract::ConnectInfo(peer));
                let active = activity.enter();
                let call = app.clone().oneshot(request);
                async move {
                    let response = call.await?;
                    Ok::<_, std::convert::Infallible>(
                        response.map(|body| body::Holding::body(body, active)),
                    )
                }
            },
        );
        connections.spawn(serve_hyper_connection(
            tcp,
            service,
            http.clone(),
            ConnectionContext {
                open,
                shutdown: shutdown.clone(),
                header_read_timeout: limits.header_read_timeout,
                connection_slot,
                peer_label: peer.to_string(),
            },
        ));
    }
    drop(listener);
    connections.close();
    if tokio::time::timeout_at(drain.at(), connections.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            open = connections.len(),
            "connections still open at the end of the shutdown deadline"
        );
    }
    Ok(())
}

/// Accept loop for Unix domain sockets, reusing [`serve_hyper_connection`] and
/// extracting OS peer credentials (`SO_PEERCRED` / `LOCAL_PEERCRED`) onto each
/// request.
#[cfg(unix)]
async fn accept_unix(
    listener: tokio::net::UnixListener,
    app: Router,
    limits: Limits,
    shutdown: CancellationToken,
    drain: Deadline,
) -> std::io::Result<()> {
    use tower::ServiceExt as _;

    let connections_budget = ConnectionBudget::new(
        limits.connections,
        limits.connections_per_ip,
        Arc::clone(&limits.trusted_proxies),
    );
    let connections = TaskTracker::new();
    let http = auto_http_builder(limits.header_read_timeout);
    loop {
        let global = tokio::select! {
            global = connections_budget.acquire_global() => global,
            () = shutdown.cancelled() => break,
        };
        let (stream, _addr) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                    ) {
                        tracing::error!(error = %e, "unix accept failed; retrying in 1s");
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            () = shutdown.cancelled() => break,
        };
        let credentials = stream.peer_cred().ok().map(|cred| UnixPeerCredentials {
            uid: cred.uid(),
            gid: cred.gid(),
            pid: cred.pid(),
        });
        let client_key = match credentials {
            Some(cred) => RateKey::Subject(format!("unix:uid={}", cred.uid)),
            None => RateKey::Global,
        };
        let Ok(connection_slot) = connections_budget
            .budget
            .admit_with_global(client_key, global)
        else {
            tracing::debug!(
                ?credentials,
                limit = limits.connections_per_ip,
                "per-peer unix connection cap reached; closing"
            );
            drop(stream);
            continue;
        };
        let peer_label = credentials
            .map(UnixPeerCredentials::peer_address)
            .unwrap_or_else(|| "unix".to_owned());
        let info = UnixConnectionInfo { credentials };
        let (activity, open) = Activity::new();
        let app = app.clone();
        let service = tower::service_fn(
            move |mut request: axum::http::Request<hyper::body::Incoming>| {
                request.extensions_mut().insert(info);
                let active = activity.enter();
                let call = app.clone().oneshot(request);
                async move {
                    let response = call.await?;
                    Ok::<_, std::convert::Infallible>(
                        response.map(|body| body::Holding::body(body, active)),
                    )
                }
            },
        );
        connections.spawn(serve_hyper_connection(
            stream,
            service,
            http.clone(),
            ConnectionContext {
                open,
                shutdown: shutdown.clone(),
                header_read_timeout: limits.header_read_timeout,
                connection_slot,
                peer_label,
            },
        ));
    }
    drop(listener);
    connections.close();
    if tokio::time::timeout_at(drain.at(), connections.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            open = connections.len(),
            "unix connections still open at the end of the shutdown deadline"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt as _;
    use turbomcp_server::{McpServerCore, MethodRouter, VersionDispatcher};

    #[derive(Clone)]
    struct Empty;

    impl McpServerCore for Empty {
        fn server_info(&self) -> turbomcp_core::Implementation {
            turbomcp_core::Implementation::new("empty", "0.1.0")
        }
    }

    fn post(session: Option<&str>, body: &serde_json::Value) -> axum::extract::Request {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(session) = session {
            request = request
                .header("mcp-session-id", session)
                .header("mcp-protocol-version", "2025-11-25");
        }
        request.body(Body::from(body.to_string())).unwrap()
    }

    fn ip(addr: &str) -> std::net::IpAddr {
        addr.parse().unwrap()
    }

    /// An IPv6 host counts by its `/64`, as for every other per-client
    /// limit: keyed by the full address, one host walked past the cap by
    /// rotating through its `/64`.
    #[test]
    fn connections_are_counted_per_client_and_a_trusted_proxy_is_not() {
        let per_ip =
            ConnectionBudget::new(16, 1, Arc::from(["10.0.0.0/8".parse::<IpNet>().unwrap()]));
        let _held = per_ip.try_admit(ip("2001:db8:1:2::1")).unwrap();
        assert!(per_ip.try_admit(ip("2001:db8:1:2::2")).is_none());
        assert!(per_ip.try_admit(ip("2001:db8:1:3::1")).is_some());

        let v4 = per_ip.try_admit(ip("203.0.113.7")).unwrap();
        assert!(
            per_ip.try_admit(ip("::ffff:203.0.113.7")).is_none(),
            "an IPv4-mapped peer is its IPv4 client"
        );
        drop(v4);
        assert!(per_ip.try_admit(ip("203.0.113.7")).is_some());

        let _proxied: Vec<_> = (0..10)
            .map(|_| per_ip.try_admit(ip("10.1.2.3")).unwrap())
            .collect();
        assert_eq!(
            per_ip.budget.open(&RateKey::client(ip("10.1.2.3"))),
            0,
            "nothing is counted for the proxy"
        );
    }

    /// A JSON answer keeps its exact size through the admission pool, so it
    /// goes out with `Content-Length`. Re-streaming the body to hold the
    /// request's slot lost the size, and every response went out chunked.
    #[tokio::test]
    async fn a_json_response_keeps_its_length_through_admission() {
        use http_body::Body as _;
        let dispatcher = VersionDispatcher::new(Empty, MethodRouter::new());
        let config = HttpConfig::new();
        let state = HttpState::new(&dispatcher, &config);
        let app = routes(dispatcher, state, &config);
        let init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            }
        });
        let resp = app.oneshot(post(None, &init)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let exact = resp.body().size_hint().exact();
        let body = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(exact, Some(body.len() as u64));
    }

    /// Ending a session is the dispatcher's to signal, and it does: it
    /// cancels the session's calls and closes its `GET` stream. The endpoint
    /// also kept a cancellation token of its own for every session id a
    /// request carried, real or made up, and only `DELETE` removed one, so
    /// the map grew with every session that idled out and every id a client
    /// invented, and past 4,096 entries it scanned itself on each new one.
    #[tokio::test]
    async fn the_endpoint_keeps_only_sessions_with_something_running() {
        let dispatcher = VersionDispatcher::new(Empty, MethodRouter::new());
        let config = HttpConfig::new();
        let state = HttpState::new(&dispatcher, &config);
        let app = routes(dispatcher, state.clone(), &config);

        let init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            }
        });
        let resp = app.clone().oneshot(post(None, &init)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sid = resp.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let resp = app.clone().oneshot(post(Some(&sid), &ping)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let get = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp")
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", &sid)
            .body(Body::empty())
            .unwrap();
        let stream = app.clone().oneshot(get).await.unwrap();
        assert_eq!(stream.status(), StatusCode::OK);
        drop(stream);

        // Ids a client made up, on a service with no terminator to vouch
        // for them.
        for n in 0..100 {
            let made_up = format!("made-up-{n}");
            let _ = app
                .clone()
                .oneshot(post(Some(&made_up), &ping))
                .await
                .unwrap();
        }
        // The one session with something running: its `GET` stream, which
        // (with the default event store) waits to be resumed.
        assert_eq!(state.resumable.sessions_held(), 1);
    }

    #[tokio::test]
    async fn duplicate_last_event_id_is_rejected() {
        let dispatcher = VersionDispatcher::new(Empty, MethodRouter::new());
        let config = HttpConfig::new();
        let state = HttpState::new(&dispatcher, &config);
        let app = routes(dispatcher, state, &config);

        let init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            }
        });
        let resp = app.clone().oneshot(post(None, &init)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sid = resp.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();

        let get = axum::http::Request::builder()
            .method("GET")
            .uri("/mcp")
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", &sid)
            .header("last-event-id", "stream-a:1")
            .header("last-event-id", "stream-b:2")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(get).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
