//! WebSocket, served as a route on the Streamable HTTP endpoint.
//!
//! WebSocket is not an MCP-spec transport; this is for deployments that
//! already speak it. It rides the HTTP stack rather than running a server of
//! its own, so the endpoint's guards apply before the upgrade exactly as they
//! do to a `POST`: the Origin and Host policy, bearer authentication (a real
//! `401` with its `WWW-Authenticate` challenge and the RFC 9728 metadata, not
//! a close frame after the `101`), both rate limiters, and graceful shutdown.
//! The separate WebSocket server this replaces had none of the accept-loop
//! resilience, no connection cap, no handshake timeout, and returned on
//! shutdown before its connections drained.
//!
//! Each connection is one session: the server's per-connection service tracks
//! its `initialize` handshake and ends the session when the socket closes. The
//! `mcp` subprotocol is selected when the client asks for it, as the official
//! SDKs' clients do.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use turbomcp_core::Identity;
use turbomcp_service::{KeyedBudget, RateKey, ServeConfig, ServerHandle};

use super::{
    HttpConfig, HttpState, PeerIp, StreamSlot, check_host, check_origin, client_key, enforce_auth,
    enforce_rate_limit, expires_at, lapsed_token_rejection, token_lapsed,
};
use crate::ws_link::{Frame, Keepalive, Link, Read, WsError, close};

/// The subprotocol the official SDKs negotiate.
const SUBPROTOCOL: &str = "mcp";

/// WebSocket on the HTTP endpoint: where it listens and how it keeps
/// connections alive. Origin policy, authentication, rate limits and the
/// message size limit come from the [`HttpConfig`] it is part of, so the two
/// can't drift apart.
#[derive(Clone)]
pub struct WebSocketConfig {
    path: String,
    ping_interval: Option<Duration>,
    max_idle_pings: Option<u32>,
    max_connections: u32,
    max_connections_per_client: u32,
    budget: KeyedBudget<RateKey>,
    serve: ServeConfig,
}

impl core::fmt::Debug for WebSocketConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebSocketConfig")
            .field("path", &self.path)
            .field("ping_interval", &self.ping_interval)
            .field("max_idle_pings", &self.max_idle_pings)
            .field("max_connections", &self.max_connections)
            .field("serve", &self.serve)
            .finish()
    }
}

impl WebSocketConfig {
    /// Accept WebSocket upgrades on `path` (e.g. `/ws`), pinging after 30s
    /// without inbound traffic, closing after 2 unanswered pings, and holding
    /// at most 1024 connections.
    ///
    /// # Panics
    /// If `path` does not start with `/`, contains whitespace or query/fragment
    /// characters (`?`, `#`), or contains axum route-capture syntax (`{`, `}`,
    /// `:`, `*`).
    #[must_use]
    pub fn new(path: impl Into<String>) -> Self {
        let path = path.into();
        assert!(
            path.starts_with('/'),
            "WebSocketConfig::new: `{path}` must start with `/`"
        );
        assert!(
            !path.bytes().any(|b| b <= 0x20 || b == 0x7f)
                && !path.contains(['?', '#', '{', '}'])
                && !path
                    .split('/')
                    .any(|segment| segment.starts_with([':', '*'])),
            "WebSocketConfig::new: `{path}` must be a literal path without whitespace, query, fragment, or route captures"
        );
        Self {
            path,
            ping_interval: Some(Duration::from_secs(30)),
            max_idle_pings: Some(2),
            max_connections: 1024,
            max_connections_per_client: 64,
            budget: KeyedBudget::new(1024, 64),
            serve: ServeConfig::new(),
        }
    }

    /// How each connection is served: its limits on handlers and control
    /// messages in flight ([`max_in_flight`](ServeConfig::max_in_flight),
    /// [`max_control_in_flight`](ServeConfig::max_control_in_flight)), how
    /// long its handlers run on after the client closes
    /// ([`eof_grace`](ServeConfig::eof_grace)), and how long a frame may
    /// wait on a client that stopped reading
    /// ([`write_timeout`](ServeConfig::write_timeout)). The rest is the
    /// route's: shutdown and the drain deadline follow the HTTP server, the
    /// identity, token and scope rules come from the upgrade's
    /// authentication, and a connection always
    /// [waits for its handlers](ServeConfig::await_handlers), so one that
    /// closes keeps its place under the connection limits until the work it
    /// started has ended. Those fields of `config` are not used.
    #[must_use]
    pub fn with_serve_config(mut self, config: ServeConfig) -> Self {
        self.serve = config;
        self
    }

    /// Ping a connection that has sent nothing for `interval`, so idle NAT
    /// and proxy timers don't cut it silently (`None` never pings, and so
    /// never notices a peer that went away without closing).
    #[must_use]
    pub fn with_ping_interval(mut self, interval: Option<Duration>) -> Self {
        self.ping_interval = interval;
        self
    }

    /// Close a connection after `max` consecutive unanswered pings (`None`
    /// keeps pinging a silent peer forever).
    #[must_use]
    pub fn with_max_idle_pings(mut self, max: Option<u32>) -> Self {
        self.max_idle_pings = max;
        self
    }

    /// Hold at most `max` connections; an upgrade past it answers `503`.
    #[must_use]
    pub fn with_max_connections(mut self, max: u32) -> Self {
        self.max_connections = max.max(1);
        self.budget = self.budget();
        self
    }

    /// Hold at most `max` connections from any one client (default 64), by
    /// authenticated subject, else source IP (an IPv6 client counts by its
    /// `/64`); an upgrade past it answers `429`. A client the endpoint can't
    /// tell apart from others (anonymous, with no peer address, as when the
    /// service is mounted without connect info) is held to
    /// [`with_max_connections`](Self::with_max_connections) only, since a
    /// per-client share would be one share for every client.
    #[must_use]
    pub fn with_max_connections_per_client(mut self, max: u32) -> Self {
        self.max_connections_per_client = max.max(1);
        self.budget = self.budget();
        self
    }

    fn budget(&self) -> KeyedBudget<RateKey> {
        KeyedBudget::new(
            self.max_connections as usize,
            self.max_connections_per_client as usize,
        )
    }

    fn keepalive(&self) -> Option<Keepalive> {
        self.ping_interval.map(|interval| Keepalive {
            interval,
            max_idle_pings: self.max_idle_pings,
        })
    }

    /// Wait, until `deadline` at the latest, for every connection to finish
    /// draining.
    pub(super) async fn drained_by(&self, deadline: tokio::time::Instant) {
        self.budget.drained_by(deadline).await;
    }
}

impl Frame for Message {
    fn text(frame: Bytes) -> Result<Self, WsError> {
        Utf8Bytes::try_from(frame)
            .map(Message::Text)
            .map_err(|_| WsError::Utf8)
    }

    fn ping() -> Self {
        Message::Ping(Bytes::new())
    }

    fn close(code: u16, reason: &'static str) -> Self {
        Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        }))
    }

    fn read(&self) -> Read<'_> {
        match self {
            Message::Text(text) => Read::Data(text.as_bytes()),
            Message::Binary(bytes) => Read::Data(bytes),
            Message::Close(_) => Read::Close,
            Message::Ping(_) | Message::Pong(_) => Read::Skip,
        }
    }
}

#[derive(Clone)]
struct WsState<H: ServerHandle> {
    server: H,
    http: HttpState<H::Service>,
    config: WebSocketConfig,
    max_message_bytes: usize,
    drain: Duration,
}

/// The upgrade route, to merge into the endpoint's router.
pub(super) fn routes<H: ServerHandle>(
    server: H,
    http: HttpState<H::Service>,
    config: &HttpConfig,
    websocket: &WebSocketConfig,
) -> Router {
    Router::new()
        .route(&websocket.path, get(upgrade::<H>))
        .with_state(WsState {
            server,
            http,
            config: websocket.clone(),
            max_message_bytes: config.max_body_bytes,
            drain: config.shutdown_timeout,
        })
}

async fn upgrade<H: ServerHandle>(
    State(state): State<WsState<H>>,
    mut parts: axum::http::request::Parts,
) -> Response {
    // Run Origin, Host, authentication, and rate-limit checks *before*
    // extracting `WebSocketUpgrade` so unauthorized or disallowed-origin
    // probes always receive 403/401/429 instead of Axum's 400 upgrade error.
    if let Some(rejection) = check_origin(&state.http.origins, &parts.headers) {
        return rejection;
    }
    if let Some(rejection) = check_host(&state.http.hosts, &parts.headers, &parts.uri) {
        return rejection;
    }
    let authenticated = match enforce_auth(&state.http, &parts.headers).await {
        // A connection on a credential past its `exp` would close the moment
        // it opened: refused like any other stream.
        Ok(Some(authenticated)) if token_lapsed(&authenticated.identity) => {
            return lapsed_token_rejection(state.http.authenticator.as_deref());
        }
        Ok(authenticated) => authenticated,
        Err(challenge) => return *challenge,
    };
    let peer = PeerIp::from_parts(&parts);
    let subject = authenticated.as_ref().and_then(|a| a.subject.as_deref());
    let client_ip = peer.client_ip(&state.http.trusted_proxies);
    if let Some(rejection) = enforce_rate_limit(&state.http, subject, client_ip).await {
        return rejection;
    }
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(upgrade) => upgrade,
        // RFC 6455 §4.2.2: a version the server doesn't speak MUST be told
        // which ones it does, so the client can retry with one.
        Err(WebSocketUpgradeRejection::InvalidWebSocketVersionHeader(_)) => {
            return (
                axum::http::StatusCode::UPGRADE_REQUIRED,
                [(axum::http::header::SEC_WEBSOCKET_VERSION, "13")],
                "unsupported WebSocket version; this server speaks 13",
            )
                .into_response();
        }
        Err(rejection) => return rejection.into_response(),
    };
    let key = client_key(subject, client_ip);
    // That charged the upgrade; every request on the socket is charged too.
    let rate = state
        .http
        .rate_limiter
        .clone()
        .map(|limiter| (limiter, key.clone()));
    let slot = match super::streams::admit(&state.config.budget, key, "connections") {
        Ok(slot) => slot,
        Err(refusal) => return *refusal,
    };
    let (identity, subject_token) = match authenticated {
        Some(a) => (Some(a.identity), a.token),
        None => (None, None),
    };
    let network = peer.network(
        &state.http.trusted_proxies,
        turbomcp_service::NetworkFacts::websocket(),
    );
    let max = state.max_message_bytes;
    upgrade
        .protocols([SUBPROTOCOL])
        .max_message_size(max)
        .max_frame_size(max)
        .on_upgrade(move |socket| {
            connection(
                state,
                socket,
                (identity, subject_token),
                network,
                rate,
                slot,
            )
        })
}

/// Serve one upgraded socket until either end closes it, the server shuts
/// down, or the credential it authenticated with expires.
async fn connection<H: ServerHandle>(
    state: WsState<H>,
    socket: WebSocket,
    (identity, subject_token): (Option<Identity>, Option<turbomcp_service::SubjectToken>),
    network: turbomcp_service::NetworkFacts,
    rate: Option<(
        Arc<dyn turbomcp_service::AsyncRateLimiter>,
        turbomcp_service::RateKey,
    )>,
    _slot: StreamSlot,
) {
    let shutdown = state.http.shutdown.child_token();
    let mut link = Link::new(socket, state.config.keepalive())
        .going_away_on(state.http.shutdown.clone())
        .with_network(network);
    if let Some((limiter, key)) = rate {
        link = link.rate_limited(limiter, key);
    }
    let close_with = link.close_with();
    let expiry = identity.as_ref().and_then(expires_at);
    let mut config = state
        .config
        .serve
        .clone()
        .with_shutdown(shutdown.clone())
        .with_drain_timeout(state.drain)
        // `_slot` is this connection's place under the limits: held until
        // every call it started has ended, not only until it closes.
        .with_await_handlers(true);
    config.identity = identity;
    config.subject_token = subject_token;
    config.scope_rules = state
        .http
        .authenticator
        .as_ref()
        .and_then(|authenticator| authenticator.scope_rules());
    let serving = turbomcp_service::serve_with(link, state.server.connection(), config);
    tokio::pin!(serving);
    let result = match expiry {
        None => serving.await,
        Some(deadline) => tokio::select! {
            result = &mut serving => result,
            () = tokio::time::sleep_until(deadline) => {
                // A token that has expired authorizes nothing more; HTTP
                // re-checks it on every request, and so, in effect, does this.
                close_with.set(close::POLICY, "credential expired");
                shutdown.cancel();
                serving.await
            }
        },
    };
    if let Err(e) = result {
        tracing::debug!(error = %e, "websocket connection ended with an error");
    }
}
