//! # turbomcp-transport-http
//!
//! The Streamable HTTP transport, both halves of it:
//!
//! - **`server`** (default): a single MCP endpoint served by **axum 0.8**
//!   ([`Http`], [`HttpConfig`], and [`service`] to mount it in an app).
//! - **`client`**: [`HttpClientTransport`], a
//!   [`Transport`](turbomcp_service::Transport) for `turbomcp-client`'s
//!   `Client` (paired with `turbomcp::client::connect_http` in the facade). **`oauth`** adds the challenge-driven
//!   OAuth 2.1 bearer source ([`oauth::OAuthSession`]).
//!
//! The two halves share the protocol's header names ([`headers`]), so they
//! can't drift apart on how either spells them.
//!
//! ## The server
//!
//! Unlike stdio (one long-lived bidirectional byte stream driven by the
//! [`serve`](turbomcp_service::serve) loop), HTTP is request/response — axum
//! owns the accept loop and concurrency. So this crate is *not* a
//! [`Transport`](turbomcp_service::Transport) impl; it is a runner that drives
//! an [`McpService`] directly: each `POST` body is decoded to a
//! [`JsonRpcMessage`](turbomcp_core::JsonRpcMessage), handed to a per-request clone of the service, and the
//! reply encoded back.
//!
//! ## Endpoint behavior (dual-stack)
//!
//! - **`POST {path}`** — body is one JSON-RPC message (batches are not
//!   supported: no current revision has them). The client MUST list both `application/json` and
//!   `text/event-stream` in `Accept` (`406` otherwise; RFC 9110 media ranges —
//!   wildcards, `q=` parameters — are honored), and a `GET` MUST list
//!   `text/event-stream`. A notification yields `202 Accepted` with no body. A
//!   request yields either `200 application/json` with the response, or — if
//!   the handler emits server→client messages mid-flight (inline bidi
//!   requests on the legacy path, progress, log messages), or is still
//!   running after [`HttpConfig::with_sse_upgrade_after`] — a
//!   `200 text/event-stream` *scoped to that request*: the request-related
//!   messages as events, then the final response, which terminates the stream
//!   (transports spec §Sending Messages). On a session (`2025-06-18` /
//!   `2025-11-25`) such a stream is resumable by default: its events carry
//!   ids, and a client that lost it sends `GET` with `Last-Event-ID` to be
//!   caught up (see [`HttpConfig::with_event_store`]). Without an event
//!   store, events carry no `id`, since an id promises a replay the endpoint
//!   couldn't give. A modern `subscriptions/listen`
//!   request yields a long-lived `200 text/event-stream` instead: the
//!   acknowledged notification first, then the opted-in change notifications.
//!   Every SSE response carries keep-alive comments (default 15s) and
//!   `X-Accel-Buffering: no` so proxies don't buffer. On `2026-07-28`,
//!   closing a request's stream cancels its call; on a `2025-06-18` /
//!   `2025-11-25` session it doesn't ("Disconnection SHOULD NOT be
//!   interpreted as the client cancelling its request"): the call runs to its
//!   end unless `notifications/cancelled`, the session's end or shutdown stops
//!   it.
//! - **`GET {path}`** — with an `Mcp-Session-Id` header: the legacy
//!   (`2025-11-25`) server→client SSE stream for that session (list_changed,
//!   resources/updated). Without `Mcp-Session-Id` on a dual-stack/stateful
//!   endpoint: `400`. On an endpoint that serves only `2026-07-28`: `405` —
//!   that revision replaced the GET stream with `subscriptions/listen`.
//! - **`DELETE {path}`** — with a [`SessionTerminator`] configured
//!   ([`HttpConfig::with_session_terminator`]): ends the `Mcp-Session-Id`
//!   session (`204`, or `404` if unknown). Without one: `405` — the
//!   `2025-11-25` spec lets a server refuse termination (sessions then expire
//!   by store eviction / idle timeout). An endpoint serving only `2026-07-28`
//!   answers `405`.
//!
//! ## Dual-stack request routing
//!
//! Modern `2026-07-28` messages are stateless (version inside the body's
//! `_meta`, or the `MCP-Protocol-Version` header) and pass through untouched;
//! an `Mcp-Session-Id` header on one is ignored, as that revision says. The
//! legacy `2025-11-25` stateful path
//! is routed from HTTP headers, and what the endpoint learns (the session, the
//! authenticated identity, the mirrored headers) is attached to the request
//! beside the message, where a client can't write:
//!
//! 1. An explicit but unsupported `MCP-Protocol-Version` header → `400`.
//! 2. Body is `initialize` → mint a session id, attach it to the message; on
//!    success the response carries it back as `Mcp-Session-Id`.
//! 3. `Mcp-Session-Id` header present → attach the session id (and, for
//!    version-less bodies, the legacy version) and dispatch; an unknown
//!    session answers `404` so the client re-initializes.
//! 4. Anything else without a session id (other than `initialize` and
//!    `server/discover`) → `400` (the legacy path requires a session).
//!
//! Every refusal at the endpoint's path carries a JSON-RPC error body (with
//! the request's id when it was read), so a client can tell this endpoint
//! from a legacy HTTP+SSE server by the body, as the 2026-07-28 fallback
//! rules have it. The exceptions are the ones that rule doesn't read: an
//! authentication challenge (`401`, or a `403` that names no missing scope),
//! which carries only its `WWW-Authenticate` header, and a `503` when the
//! authenticator can't reach what it checks tokens against, which carries
//! `Retry-After`. A `400` always has a body, including a malformed
//! `Authorization` header's.
//!
//! ## Security
//!
//! - **Origin / DNS-rebinding guard:** a request carrying an `Origin` header that
//!   isn't on the allowlist is rejected with `403`. The default allowlist is
//!   empty, so only `Origin`-less (non-browser) clients pass — the secure default
//!   for a local server. Use [`HttpConfig::with_allowed_origin`] /
//!   [`HttpConfig::with_any_origin_allowed`] to widen it. For defense in depth against
//!   non-browser clients (which can spoof `Host` and send no `Origin`),
//!   [`HttpConfig::with_allowed_host`] pins the server's expected `Host`(s) and rejects
//!   others with `403`.
//! - **Body limit:** `POST` bodies above [`HttpConfig::with_max_body_bytes`] (default
//!   1 MiB) are rejected with `413`.
//! - **CORS:** follows the Origin policy. Each allowed origin (or any, under
//!   [`HttpConfig::with_any_origin_allowed`]) gets CORS headers that work with
//!   bearer auth: `Authorization` and the request's own headers allowed by
//!   name, `Mcp-Session-Id`/`WWW-Authenticate`/`Retry-After` exposed. With no
//!   origin allowed (the default), there are none.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod headers;

// Standalone re-exports for types that appear in this crate's public signatures.
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use ipnet::IpNet;
pub use turbomcp_core::{Identity, ProtocolVersion};
pub use turbomcp_service::{
    AsyncRateLimiter, CancellationToken, HttpAuthenticator, McpService, ServerHandle,
    SessionTerminator,
};

#[cfg(any(
    feature = "client",
    feature = "websocket-client",
    all(feature = "client", feature = "websocket")
))]
mod bearer;
#[cfg(any(
    feature = "client",
    feature = "websocket-client",
    all(feature = "client", feature = "websocket")
))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(
        feature = "client",
        feature = "websocket-client",
        all(feature = "client", feature = "websocket")
    )))
)]
pub use bearer::{BearerSource, Zeroizing};

#[cfg(any(
    feature = "websocket-server",
    feature = "websocket-client",
    all(feature = "websocket", any(feature = "server", feature = "client"))
))]
mod ws_link;
#[cfg(any(
    feature = "websocket-server",
    feature = "websocket-client",
    all(feature = "websocket", any(feature = "server", feature = "client"))
))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(
        feature = "websocket-server",
        feature = "websocket-client",
        all(feature = "websocket", any(feature = "server", feature = "client"))
    )))
)]
pub use ws_link::WsError;

#[cfg(any(
    feature = "websocket-client",
    all(feature = "client", feature = "websocket")
))]
mod ws_client;
#[cfg(any(
    feature = "websocket-client",
    all(feature = "client", feature = "websocket")
))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(
        feature = "websocket-client",
        all(feature = "client", feature = "websocket")
    )))
)]
pub use ws_client::{WebSocketClientConfig, WebSocketClientTransport, connect_websocket};

#[cfg(feature = "server")]
mod server;
#[cfg(any(
    feature = "websocket-server",
    all(feature = "server", feature = "websocket")
))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(
        feature = "websocket-server",
        all(feature = "server", feature = "websocket")
    )))
)]
pub use server::WebSocketConfig;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use server::{
    BoxError, EventFuture, EventStore, EventStoreError, Http, HttpBody, HttpConfig, HttpService,
    InMemoryEventStore, SsePolling, StoredEvent, service,
};

#[cfg(feature = "client")]
mod client;

/// The HTTP client [`HttpClientTransport`] sends through, re-exported so a
/// client you hand it (your own proxy, roots, client certificate) is the
/// same `reqwest` it takes. It is a public dependency: a `reqwest` major is a
/// TurboMCP major.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use reqwest;

/// Entry points for `fuzz/`; compiled only under `cfg(fuzzing)`. Not API.
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    #[cfg(feature = "client")]
    pub use crate::client::fuzz_sse;
    #[cfg(feature = "server")]
    pub use crate::server::fuzzing::{client_ip, request_headers};
}
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use client::{
    FetchedCard, HttpClientError, HttpClientLimits, HttpClientTransport, fetch_server_card,
    fetch_server_card_with,
};

#[cfg(feature = "oauth")]
#[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
pub mod oauth;
