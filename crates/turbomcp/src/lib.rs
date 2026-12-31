//! # turbomcp
//!
//! The TurboMCP v4 SDK facade: a single crate that re-exports the layered
//! workspace crates and the `#[server]` / `#[tool]` / `#[resource]` / `#[prompt]`
//! macros, plus a [`prelude`] for the common imports.
//!
#![cfg_attr(feature = "server", doc = "```")]
#![cfg_attr(not(feature = "server"), doc = "```ignore")]
//! use turbomcp::prelude::*;
//!
//! #[derive(Clone)]
//! struct Hello;
//!
//! #[server(name = "hello", version = "1.0.0")]
//! impl Hello {
//!     /// Say hello to someone.
//!     #[tool]
//!     async fn hello(&self, name: String) -> McpResult<String> {
//!         Ok(format!("Hello, {name}!"))
//!     }
//! }
//!
//! # async fn run() -> Result<(), turbomcp::ProtocolError> {
//! // Logs MUST go to stderr — stdout carries the MCP protocol framing.
//! Hello.run_stdio().await
//! # }
//! ```
//!
//! ## Tool return types
//!
//! A `#[tool]` returns `String`/`&str`, any numeric or `bool` scalar, `()`
//! (empty success), `Json<T>` (structured output — the value lands in
//! `structuredContent` and the macro generates the tool's `outputSchema` from
//! `T`), `Image` / `Audio` (base64 `data` + `mime_type` → a content
//! block), or a [`neutral::CallToolResult`] — each optionally wrapped in
//! [`McpResult`]. Ordinary handler errors become tool results with
//! `isError: true`. The dispatcher handles input requests, missing
//! capabilities, insufficient scopes and explicit RPC errors separately.
//!
#![cfg_attr(feature = "server", doc = "```")]
#![cfg_attr(not(feature = "server"), doc = "```ignore")]
//! use turbomcp::prelude::*;
//! use turbomcp::{Image, Json};
//!
//! #[derive(turbomcp::serde::Serialize, turbomcp::schemars::JsonSchema)]
//! #[serde(crate = "turbomcp::serde")]
//! #[schemars(crate = "turbomcp::schemars")]
//! struct Stats { count: u64, mean: f64 }
//!
//! #[derive(Clone)]
//! struct Kitchen;
//!
//! #[server(name = "kitchen-sink", version = "1.0.0")]
//! impl Kitchen {
//!     /// A bare scalar becomes a text content block.
//!     #[tool]
//!     async fn add(&self, a: i64, b: i64) -> i64 { a + b }
//!
//!     /// `Json<T>` becomes `structuredContent` + a generated `outputSchema`.
//!     #[tool]
//!     async fn stats(&self) -> Json<Stats> { Json(Stats { count: 3, mean: 1.5 }) }
//!
//!     /// `Image`/`Audio` become a single image/audio content block.
//!     #[tool]
//!     async fn chart(&self) -> Image {
//!         Image::new(String::new(), "image/png")
//!     }
//!
//!     /// Invalid parameters here produce a tool-level error.
//!     #[tool]
//!     async fn divide(&self, a: f64, b: f64) -> McpResult<f64> {
//!         if b == 0.0 {
//!             return Err(McpError::invalid_params("b must be non-zero"));
//!         }
//!         Ok(a / b)
//!     }
//! }
//! ```
//!
//! On `2025-06-18` and `2025-11-25`, `structuredContent` must be a JSON object,
//! so a `Json<T>` serializing to a scalar or array carries its value in the
//! text mirror only there; the `2026-07-28` wire accepts any JSON value.
//!
//! ## RPC middleware
//!
//! Cross-cutting concerns wrap the server as [`tower::Layer`]s over
//! `Service<McpRequest>` — one `call` for every method under every
//! transport: `MyServer.into_server().layer(TracingLayer).serve(stdio())`.
//! Adding a layer costs nothing else; the runtime still wires sessions,
//! `DELETE` and graceful shutdown on every transport. `tower` itself
//! is re-exported as [`tower`] so the `Layer` you write is the one the SDK
//! expects. Start from [`TracingLayer`] (the shape in 30 lines) and the
//! [`middleware` example](https://github.com/Epistates/turbomcp/blob/main/crates/turbomcp/examples/middleware.rs).
//!
//! Auth and rate limiting are *not* RPC middleware here: both need the HTTP
//! request a JSON-RPC frame no longer carries, so they are transport-level seams
//! (`HttpConfig::with_authenticator` / `with_rate_limiter`, feature `http`).
//! Per-tool authorization is `#[tool(scopes(…))]`.
//!
//! ## Bring your own transport (one-shot dispatch)
//!
//! When embedding a server inside a custom transport or serverless runtime
//! (AWS Lambda, Cloudflare Workers, a message broker, or an existing RPC
//! frame loop), build the [`VersionDispatcher`] once and hand each decoded
//! [`JsonRpcMessage`] to [`VersionDispatcher::dispatch_one`]:
//!
#![cfg_attr(feature = "server", doc = "```")]
#![cfg_attr(not(feature = "server"), doc = "```ignore")]
//! use serde_json::json;
//! use turbomcp::prelude::*;
//! use turbomcp::{JsonRpcMessage, JsonRpcRequest, McpRequest};
//!
//! #[derive(Clone)]
//! struct Echo;
//!
//! #[server(name = "echo", version = "1.0.0")]
//! impl Echo {
//!     #[tool]
//!     async fn echo(&self, text: String) -> String { text }
//! }
//!
//! # async fn handle_lambda_event(
//! #     body: &[u8],
//! # ) -> Result<Option<JsonRpcMessage>, Box<dyn std::error::Error>> {
//! // Build the dispatcher once (cheap to clone across requests).
//! let dispatcher = Echo.into_server().build();
//!
//! // Decode one JSON-RPC message and dispatch it with optional request metadata
//! // (for example an authenticated Identity or SessionId via `.with(...)`).
//! let incoming: JsonRpcMessage = serde_json::from_slice(body)?;
//! let reply = dispatcher.dispatch_one(McpRequest::new(incoming)).await?;
//! # let _ = json!({ "ok": reply.is_some() });
//! # Ok(reply)
//! # }
//! ```
//!
//! [`VersionDispatcher::dispatch_one`] isolates handler panics into `-32603`
//! internal errors and runs the same version-neutral dispatch pipeline as
//! stdio, Streamable HTTP, and WebSocket. For Axum integration with full
//! Streamable HTTP + SSE support, see [`http::service`] (feature `http`).
#![forbid(unsafe_code)]
// docs.rs builds with `--cfg docsrs` on nightly so every feature-gated item
// renders with the feature that unlocks it.
#![cfg_attr(docsrs, feature(doc_cfg))]
// Every example in these docs is a real doctest — they are the API contract
// users read first, so they compile or the build fails.
#![warn(missing_docs)]

extern crate self as turbomcp;

// ---- foundation -------------------------------------------------------------

pub use turbomcp_core::{
    Claims, ConnectionId, DropGuard, Extensions, Identity, Implementation, JsonRpcError,
    JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, LogLevel, McpError,
    McpErrorKind, McpRequest, McpResult, ObservedHeaders, ProtocolVersion, RequestContext,
    RequestId, SessionId, TraceContext, codes,
};

/// Scope hierarchies: when a broader OAuth scope covers a narrower one
/// ([`PrefixHierarchy`](scopes::PrefixHierarchy),
/// [`ImpliedScopes`](scopes::ImpliedScopes), or your own
/// [`ScopeHierarchy`](scopes::ScopeHierarchy)), declared on the authenticator
/// (`ResourceServer::scope_hierarchy`, feature `auth`) and honored by every
/// scope check.
pub use turbomcp_core::scopes;

/// Version-stable, handler-facing types (the surface user handlers speak).
pub use turbomcp_protocol::neutral;

/// The MCP method-name constants (`methods::request::TOOLS_CALL`, …). Match on
/// these rather than string literals in RPC middleware — a literal is where a
/// renamed method silently stops matching.
pub use turbomcp_protocol::methods;

/// MCP Server Cards (SEP-2127): the public document that describes a remote
/// server before anyone connects. Serve one with
/// `HttpConfig::with_server_card` (feature `http-server`); fetch one with
/// `client::fetch_server_card` (feature `http-client`).
pub use turbomcp_protocol::server_card;

/// Reading the component tags that `#[tool(tags(…))]` / `#[resource(tags(…))]`
/// / `#[prompt(tags(…))]` write into a component's `_meta`.
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::tags;

/// Progressive disclosure: which components a given caller may see — and
/// therefore reach. Install with
/// [`ServerBuilder::with_visibility`](ServerBuilder::with_visibility).
///
/// A hidden component is refused *exactly as one that does not exist*, since a
/// distinct "forbidden" answer would disclose what the policy is hiding.
/// [`Visibility`] covers the two common cases (hide by tag, hide what the
/// caller lacks the scopes for); implement [`VisibilityPolicy`] — a bare
/// closure will do — for anything else, including per-session unlocking keyed
/// on your own store.
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::visibility;

#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::{ComponentKind, Visibility, VisibilityPolicy, VisibleComponent};

// ---- service seam + codec ---------------------------------------------------

pub use serde;
pub use serde_json;
#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[cfg_attr(docsrs, doc(cfg(feature = "simd")))]
pub use turbomcp_core::codec::SonicRsCodec;
pub use turbomcp_core::codec::{Codec, CodecError, DefaultCodec, SerdeJsonCodec};
pub use turbomcp_core::meta;
pub use turbomcp_service::{
    CancellationToken, Delivery, EndedSession, McpService, NetworkFacts, Peer, PeerClosed, Pipe,
    ProtocolError, Serve, ServeConfig, ServerHandle, SessionEndReason, SessionObserver,
    StartedSession, Transport, TransportCapabilities, serve, serve_with,
};

/// RPC middleware: [`tower::Layer`]s over the `Service<McpRequest>` seam,
/// applying identically under stdio, HTTP, and WebSocket.
///
/// [`TracingLayer`] wraps each RPC in a `tracing` span naming the method — it is
/// also the smallest complete worked example of the shape (see its source).
/// Compose it, or your own, around the built dispatcher:
///
#[cfg_attr(feature = "server", doc = "```no_run")]
#[cfg_attr(not(feature = "server"), doc = "```ignore")]
/// use turbomcp::prelude::*;
/// use turbomcp::TracingLayer;
///
/// # #[derive(Clone)]
/// # struct MyServer;
/// # #[server(name = "my-server", version = "1.0.0")]
/// # impl MyServer {
/// #     #[tool]
/// #     async fn ping(&self) -> String { "pong".into() }
/// # }
/// # async fn run() -> Result<(), turbomcp::ProtocolError> {
/// // What `run_stdio()` does, with one layer added.
/// MyServer.into_server().layer(TracingLayer).serve(stdio()).await
/// # }
/// ```
///
/// See the [`middleware` example](https://github.com/Epistates/turbomcp/blob/main/crates/turbomcp/examples/middleware.rs)
/// for an observing layer and a short-circuiting one, and
/// [`MIGRATION.md`](https://github.com/Epistates/turbomcp/blob/main/crates/turbomcp/MIGRATION.md)
/// for the mapping from v3's `McpMiddleware` hooks.
pub use turbomcp_service::TracingLayer;

/// The service [`TracingLayer`] produces.
pub use turbomcp_service::Tracing;

/// Bound each request: one not answered in time gets a JSON-RPC timeout
/// error. `tower`'s own `Timeout` changes the seam's error type, so it
/// doesn't compose onto a server; this does.
pub use turbomcp_service::{Timeout, TimeoutLayer};

/// Re-export of [`tower`], version-matched to the one behind [`McpService`], so
/// middleware written against it composes without a duplicate-crate mismatch.
pub use tower;

/// The attribute for implementing the framework's `dyn` seams
/// (`Interceptor`, `Extension`, `SessionBackend`, `TaskBackend`) and the
/// client's handlers.
pub use async_trait::async_trait;

// ---- server -----------------------------------------------------------------

/// Server composition: mount several servers under prefixes and serve them as
/// one. Tools and prompts are namespaced `{prefix}__{name}`; resource URIs are
/// left alone (a URI is already a namespace, and rewriting one makes it a lie).
///
/// ```no_run
/// use turbomcp::prelude::*;
/// use turbomcp::{Composite, Implementation};
///
/// # #[derive(Clone)] struct Weather;
/// # #[server(name = "weather", version = "1.0.0")]
/// # impl Weather { #[tool] async fn forecast(&self) -> String { "sunny".into() } }
/// # #[derive(Clone)] struct News;
/// # #[server(name = "news", version = "1.0.0")]
/// # impl News { #[tool] async fn headlines(&self) -> String { "…".into() } }
/// # async fn run() -> McpResult<()> {
/// // Serves `weather__forecast` and `news__headlines`.
/// let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
///     .mount("weather", Weather.into_server())?
///     .mount("news", News.into_server())?
///     .into_server()
///     .build();
/// # Ok(()) }
/// ```
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::{Composite, CompositeServer};

/// Carrying change notifications across replicas: see
/// [`ServerBuilder::with_notification_bus`].
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::bus;

/// Typed interceptors over each operation's neutral request and result: see
/// [`ServerBuilder::with_interceptor`].
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::intercept;

/// Amending every tool's definition, and the calls that reach it, in one
/// place: see [`ServerBuilder::with_tool_transform`].
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::tool_transform;

/// The server half of an extension (SEP-2133): its own methods, call
/// augmentation and subscriptions. Register with
/// [`ServerBuilder::with_extension`].
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::{
    CallAugmentRequest, CallRunner, Extension, ExtensionRequest, SubscribeOutcome,
};

#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_server::{
    Audio, CachePolicies, CallToolContext, Cancellation, CancelledContext, CapabilityFlags,
    ClientHandle, CompleteContext, DispatcherSessionTerminator, Elicited, ExpiredSession,
    GetPromptContext, Image, InitializeContext, InputWaiter, IntoCallToolResult,
    IntoGetPromptResult, IntoReadResourceResult, IntoServerBuilder, Json, LegacySessionAdapter,
    ListPromptsContext, ListResourceTemplatesContext, ListResourcesContext, ListToolsContext,
    LocalBus, LocalRedeemer, LogSender, McpServerCore, MethodRouter, NewTask, NotificationBus,
    Params, ProgressReporter, ReadResourceContext, RequestStateRedeemer, RootsChangedHandler,
    Server, ServerBuilder, ServerConfig, ServerNotifier, SessionBackend, SessionError,
    SessionState, SessionStore, Subscriber, TaskBackend, TaskError, TaskHandle, TaskLink,
    TaskOutcome, TaskOwner, TaskSnapshot, TaskStatus, TaskStore, TaskUpdate, ToolTransform,
    UriTemplate, UriTemplateError, VersionDispatcher, WatchContext, WithCompletions, WithPrompts,
    WithResources, WithTools,
};

/// Re-export of [`schemars`] for deriving `JsonSchema` on `#[tool]` argument
/// structs and [`Json`] structured-output types, so downstream crates don't pin
/// a separate `schemars` version. When `schemars` is not a direct dependency,
/// add `#[schemars(crate = "turbomcp::schemars")]` alongside
/// `#[derive(turbomcp::schemars::JsonSchema)]`.
pub use schemars;

// ---- transports -------------------------------------------------------------

/// stdio: [`stdio()`] is the transport to [`serve`](ServerBuilder::serve) on,
/// dual-stack like the macro's `run_stdio()` (every revision the server
/// accepts, stateful clients included):
///
#[cfg_attr(feature = "server", doc = "```no_run")]
#[cfg_attr(not(feature = "server"), doc = "```ignore")]
/// use turbomcp::prelude::*;
///
/// # #[derive(Clone)]
/// # struct MyServer;
/// # #[server(name = "my-server", version = "1.0.0")]
/// # impl MyServer {
/// #     #[tool]
/// #     async fn ping(&self) -> String { "pong".into() }
/// # }
/// # async fn run() -> Result<(), turbomcp::ProtocolError> {
/// MyServer.into_server().with_logging().serve(stdio()).await
/// # }
/// ```
///
/// Wrap it in a [`Pipe`] to set a [`ServeConfig`] (shutdown token, drain and
/// write timeouts, concurrency).
pub use turbomcp_service::io::{LineTransport, StdioError, StdioTransport, stdio};

/// An in-memory connection: the two ends of one transport in one process,
/// each frame encoded and decoded as on a real wire.
pub use turbomcp_service::memory;

/// Testing a server in memory, with no process, socket, or duplex boilerplate.
///
/// [`serve`](testing::serve) serves a server on one end of an
/// [in-memory pair](memory::pair) and returns the other end as a
/// [`MemoryTransport`](testing::MemoryTransport) to send and receive frames on
/// yourself:
///
/// ```no_run
/// use turbomcp::prelude::*;
///
/// #[derive(Clone)]
/// struct Adder;
///
/// #[server(name = "adder", version = "1.0.0")]
/// impl Adder {
///     #[tool]
///     async fn add(&self, a: i64, b: i64) -> i64 { a + b }
/// }
///
/// # fn run() {
/// let _transport = turbomcp::testing::serve(Adder.into_server());
/// # }
/// ```
///
/// With the `client` feature enabled, `testing::connect` connects a real
/// `Client` to the other end directly, handshake and version negotiation
/// included.
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod testing {
    use turbomcp_service::{Serve as _, ServerHandle};

    pub use turbomcp_service::memory::{MemoryTransport, pair};

    /// A server `testing::serve` (and `testing::connect`, feature `client`)
    /// can run: a [`ServerBuilder`](crate::ServerBuilder)
    /// (`MyServer.into_server()`), or a [`Server`](crate::Server) with its
    /// middleware (`….layer(…)`). Sealed: those two are the servers there are.
    pub trait TestServer: sealed::Sealed {
        /// What the transport serves.
        type Handle: ServerHandle;
        /// Finish building it.
        fn into_handle(self) -> Self::Handle;
    }

    mod sealed {
        pub trait Sealed {}
        impl<S> Sealed for crate::ServerBuilder<S> {}
        impl<S, L> Sealed for crate::Server<S, L> {}
    }

    impl<S> TestServer for crate::ServerBuilder<S>
    where
        S: crate::McpServerCore + Clone + Send + Sync + 'static,
    {
        type Handle = crate::Server<S>;
        fn into_handle(self) -> Self::Handle {
            crate::Server::new(self.build())
        }
    }

    impl<S, L> TestServer for crate::Server<S, L>
    where
        Self: ServerHandle,
    {
        type Handle = Self;
        fn into_handle(self) -> Self {
            self
        }
    }

    /// Serve `server` on one end of an in-memory pair, on a task of its own
    /// until the other end closes, and return that end: a transport to send
    /// the server frames on and read its answers from, as a client would.
    #[must_use]
    pub fn serve<S>(server: S) -> MemoryTransport
    where
        S: TestServer,
        S::Handle: 'static,
    {
        let (server_end, client_end) = pair();
        let handle = server.into_handle();
        // The server's outcome is the other end's to observe: a server that
        // fails closes its end, which reads as the connection ending.
        tokio::spawn(async move {
            let _ = server_end.serve(handle).await;
        });
        client_end
    }

    /// Serve `server` in memory and connect `client` to it. The server runs
    /// on a task of its own until the client's end closes.
    ///
    /// ```no_run
    /// use turbomcp::prelude::*;
    /// use turbomcp::client::ClientBuilder;
    ///
    /// #[derive(Clone)]
    /// struct Adder;
    ///
    /// #[server(name = "adder", version = "1.0.0")]
    /// impl Adder {
    ///     #[tool]
    ///     async fn add(&self, a: i64, b: i64) -> i64 { a + b }
    /// }
    ///
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = turbomcp::testing::connect(Adder.into_server(), ClientBuilder::new("t", "1")).await?;
    /// let tools = client.list_tools().await?;
    /// assert_eq!(tools.tools[0].name, "add");
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// The client's handshake failing.
    #[cfg(feature = "client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "client")))]
    pub async fn connect(
        server: impl TestServer,
        client: crate::client::ClientBuilder,
    ) -> crate::client::ClientResult<crate::client::Client> {
        client.connect(serve(server)).await
    }
}

/// Streamable HTTP transport (axum 0.8). Enable the server half with the
/// `http-server` feature (or its `http` alias); the client half is the
/// independent `http-client` feature.
///
/// Serve a builder on [`Http`](http::Http), with or without middleware; the
/// runtime wires supported revisions, `DELETE` session termination and
/// graceful `subscriptions/listen` close either way:
///
/// ```no_run
/// use turbomcp::prelude::*;
/// use turbomcp::http::{Http, HttpConfig};
///
/// #[derive(Clone)]
/// struct MyServer;
///
/// #[server(name = "my-server", version = "1.0.0")]
/// impl MyServer {
///     #[tool]
///     async fn ping(&self) -> String { "pong".into() }
/// }
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let addr = "127.0.0.1:8080".parse()?;
/// MyServer.into_server().serve(Http::bind(addr).with_config(HttpConfig::new())).await?;
///
/// // With RPC middleware (e.g. the telemetry `TraceContextLayer`):
/// MyServer.into_server().layer(turbomcp::TracingLayer).serve(Http::bind(addr)).await?;
/// # Ok(())
/// # }
/// ```
///
/// [`service`](http::service) builds the endpoint as a `tower` service to
/// mount inside a larger app (in axum, with `Router::fallback_service`).
///
/// WebSocket (feature `websocket`, or `websocket-server` for this half
/// alone; not an MCP-spec transport) is a route on the same endpoint, behind
/// the same guards:
/// `HttpConfig::new().with_websocket(WebSocketConfig::new("/ws"))`. Connect
/// to it with `client::connect_websocket` (feature `websocket-client`).
#[cfg(feature = "http-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "http-server")))]
pub mod http {
    pub use turbomcp_service::SessionTerminator;
    pub use turbomcp_transport_http::{
        EventFuture, EventStore, EventStoreError, Http, HttpBody, HttpConfig, HttpService,
        InMemoryEventStore, SsePolling, StoredEvent, service,
    };

    #[cfg(any(feature = "websocket", feature = "websocket-server"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(feature = "websocket", feature = "websocket-server")))
    )]
    pub use turbomcp_transport_http::WebSocketConfig;
}

/// OAuth 2.1 resource-server auth (bearer-token validation via JWT, RFC 7662
/// introspection, or constant-time [`auth::StaticTokenValidator`] /
/// [`auth::StaticBearerAuthenticator`], plus RFC 9728 metadata) and the OAuth
/// 2.1 client flows under `auth::client` (feature `client-oauth`, including
/// PKCE, client credentials, SEP-990 ID-JAG, and SEP-1933 workload identity
/// federation). Enable with the `auth` feature, then protect an HTTP endpoint
/// with `http::HttpConfig::with_authenticator` (feature `http` / `http-server`).
#[cfg(feature = "auth")]
#[cfg_attr(docsrs, doc(cfg(feature = "auth")))]
pub use turbomcp_auth as auth;

/// The HTTP authentication seam (implemented by `auth::ResourceServer`, feature
/// `auth`), plus [`ScopeChallenge`] and [`bearer_of`].
#[cfg(any(feature = "http-server", feature = "auth"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "http-server", feature = "auth"))))]
pub use turbomcp_service::{
    AuthDecision, AuthFuture, HttpAuthenticator, ScopeChallenge, SubjectToken, bearer_of,
};

/// The HTTP rate-limiting seam + the in-process `governor`-backed default.
/// Apply with [`HttpConfig::with_rate_limiter`](http::HttpConfig::with_rate_limiter).
#[cfg(feature = "http-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "http-server")))]
pub use turbomcp_service::{
    AsyncRateLimiter, GovernorRateLimiter, RateKey, RateLimitFuture, RateLimiter,
};

/// OpenTelemetry observability on the MCP semantic conventions: the
/// [`TraceContextLayer`](telemetry::TraceContextLayer) (server spans named
/// `{mcp.method.name} {target}`, continuing the caller's trace from `_meta`,
/// identity and session recorded as keyed hashes), the
/// [`MetricsLayer`](telemetry::MetricsLayer) (`mcp.server.operation.duration`
/// plus an in-flight counter), with `client` also `telemetry::ClientTelemetry`
/// for what the client sends and receives (`ClientBuilder::with_observer`),
/// and an optional OTLP export pipeline (traces + metrics; feature
/// `otlp-grpc` or `otlp-http`, or `otlp` for both). Enable with the
/// `telemetry` feature.
#[cfg(feature = "telemetry")]
#[cfg_attr(docsrs, doc(cfg(feature = "telemetry")))]
pub use turbomcp_telemetry as telemetry;

/// The MCP client: [`client::ClientBuilder`] runs the handshake + version
/// negotiation, then [`client::Client`] speaks the typed [`neutral`] API
/// (including SEP-2549 response caching configured via [`client::CacheConfig`]
/// and SEP-2260 stream-origin tracking via [`client::InboundStreamOrigin`]).
/// Enable with the `client` feature; add `http-client` for
/// `client::HttpClientTransport` / `client::connect_http`, or
/// `websocket-client` for `client::connect_websocket`.
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client {
    pub use turbomcp_client::*;

    #[cfg(any(feature = "http-client", feature = "websocket-client"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(feature = "http-client", feature = "websocket-client")))
    )]
    pub use turbomcp_transport_http::{BearerSource, RequestAuthorization, Zeroizing};

    #[cfg(feature = "http-client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "http-client")))]
    pub use turbomcp_transport_http::{
        DirectHttpFuture, FetchedCard, HttpClientError, HttpClientLimits, HttpClientTransport,
        HttpDirectRequester, fetch_server_card, fetch_server_card_with, reqwest,
    };

    #[cfg(feature = "http-client")]
    struct HttpDirectAdapter(HttpDirectRequester);

    #[cfg(feature = "http-client")]
    impl turbomcp_client::DirectRequest for HttpDirectAdapter {
        fn supports_direct_requests(&self) -> bool {
            true
        }

        fn try_send_direct<'a>(
            &'a self,
            request: &'a turbomcp_core::JsonRpcRequest,
            facts: &'a turbomcp_core::Extensions,
        ) -> Option<turbomcp_client::DirectRequestFuture<'a>> {
            if !HttpDirectRequester::supports_request(request) {
                return None;
            }
            Some(Box::pin(async move {
                self.0
                    .send_request(request, facts)
                    .await
                    .map_err(|err| match err {
                        HttpClientError::Closed => ClientError::Closed,
                        HttpClientError::InvalidFrame(frame) => {
                            ClientError::Decode(frame.to_string())
                        }
                        other => ClientError::Transport(other.to_string()),
                    })
            }))
        }
    }

    /// Connect a [`Client`] using a pre-configured [`HttpClientTransport`],
    /// executing independent HTTP requests directly on the caller's task
    /// rather than serializing them through the connection actor.
    ///
    /// # Errors
    /// Propagates handshake failures.
    #[cfg(feature = "http-client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "http-client")))]
    pub async fn connect_http_transport(
        builder: ClientBuilder,
        transport: HttpClientTransport,
    ) -> ClientResult<Client> {
        let direct = std::sync::Arc::new(HttpDirectAdapter(transport.direct_requester()));
        builder.connect_with_direct(transport, direct).await
    }

    /// Connect a [`Client`] to an MCP server over Streamable HTTP at `url`,
    /// running the handshake.
    ///
    /// # Errors
    /// Propagates handshake failures; a transport that can't be built is
    /// [`ClientError::Protocol`].
    #[cfg(feature = "http-client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "http-client")))]
    pub async fn connect_http(
        builder: ClientBuilder,
        url: impl Into<String>,
    ) -> ClientResult<Client> {
        let transport =
            HttpClientTransport::new(url).map_err(|e| ClientError::Protocol(e.to_string()))?;
        connect_http_transport(builder, transport).await
    }

    #[cfg(feature = "websocket-client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "websocket-client")))]
    pub use turbomcp_transport_http::{
        WebSocketClientConfig, WebSocketClientTransport, WsError, connect_websocket,
    };

    /// Coordinated HTTP OAuth authorization and token refresh.
    #[cfg(feature = "client-oauth")]
    #[cfg_attr(docsrs, doc(cfg(feature = "client-oauth")))]
    pub use turbomcp_transport_http::oauth;
}

/// The Tasks extension (`io.modelcontextprotocol/tasks`, SEP-2663):
/// register [`ext_tasks::TasksExtension`] with `ServerBuilder::with_extension`
/// to answer `tools/call` with an async task handle. Enable with the
/// `ext-tasks` feature.
#[cfg(feature = "ext-tasks")]
#[cfg_attr(docsrs, doc(cfg(feature = "ext-tasks")))]
pub use turbomcp_ext_tasks as ext_tasks;

/// The Skills extension (`io.modelcontextprotocol/skills`): register
/// `skills::SkillsExtension` with `ServerBuilder::with_extension` to publish
/// Agent Skills as resources, and use the typed discovery/verification helpers
/// on `client`. Enable with `ext-skills` and/or `ext-skills-client`.
#[cfg(any(feature = "ext-skills", feature = "ext-skills-client"))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(feature = "ext-skills", feature = "ext-skills-client")))
)]
pub mod skills {
    pub use turbomcp_ext_skills::*;
}

/// MCP Apps (`io.modelcontextprotocol/ui`): register
/// `apps::AppsExtension` with `ServerBuilder::with_extension` to associate
/// tools with `ui://` HTML resources and negotiate host UI support. Enable
/// with `ext-apps` and/or `ext-apps-client`.
#[cfg(any(feature = "ext-apps", feature = "ext-apps-client"))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(feature = "ext-apps", feature = "ext-apps-client")))
)]
pub mod apps {
    pub use turbomcp_ext_apps::*;
}

/// The Events extension (`io.modelcontextprotocol/events`): register
/// `events::EventsExtension` with `ServerBuilder::with_extension` to expose
/// poll, push and webhook event delivery, and use the typed client helpers to
/// subscribe. Enable with `ext-events` and/or `ext-events-client`.
#[cfg(any(feature = "ext-events", feature = "ext-events-client"))]
#[cfg_attr(
    docsrs,
    doc(cfg(any(feature = "ext-events", feature = "ext-events-client")))
)]
pub mod events {
    pub use turbomcp_ext_events::*;
}

/// The gateway: [`proxy::RemoteServer`] serves an upstream MCP server (a
/// command over stdio or an endpoint with `http-client` or `websocket-client`) as if it were
/// local, to bridge it across transports and revisions or mount it in a
/// [`Composite`] beside your own tools. Enable with the `proxy` feature.
#[cfg(feature = "proxy")]
#[cfg_attr(docsrs, doc(cfg(feature = "proxy")))]
pub use turbomcp_proxy as proxy;

// ---- macros -----------------------------------------------------------------

#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub use turbomcp_macros::{
    completion, mcp_header, on_cancelled, on_initialize, prompt, resource, server, tool,
};

/// Support items referenced by `#[server]`-generated code. **Not** a stable API
/// — do not depend on it directly; it exists only so generated code has a single
/// rooted path (`::turbomcp::__macros::…`) for its dependencies.
#[cfg(feature = "server")]
#[doc(hidden)]
pub mod __macros {
    pub use schemars;
    pub use serde;
    pub use serde_json;

    pub use turbomcp_core::meta::keys::SCOPES as SCOPES_META_KEY;
    pub use turbomcp_core::meta::keys::TAGS as TAGS_META_KEY;
    pub use turbomcp_core::{McpError, McpResult};
    pub use turbomcp_protocol::neutral;
    pub use turbomcp_server::__macro_support::{
        assert_header_param, built_once, close_object_schema, decode_arguments,
        decode_prompt_arguments, doc_description, extend_object_schema, mark_mcp_header,
        match_uri_template, normalize_input_schema, parse_argument, prompt_arguments,
        validate_uri_template, with_server_icons,
    };
}

/// The common imports for building a server, including the types a tool
/// takes and returns (`Json`, `Image`, `Audio`, `Params`). A name you import
/// yourself, `axum::Json` say, takes precedence over the glob.
///
/// The transports live in their modules (`http::Http`, `http::HttpConfig`).
pub mod prelude {
    pub use crate::neutral;
    pub use turbomcp_core::{
        Implementation, LogLevel, McpError, McpErrorKind, McpResult, RequestContext, RequestId,
    };
    pub use turbomcp_protocol::neutral::ElicitationSchemaBuilder;
    #[cfg(feature = "server")]
    #[cfg_attr(docsrs, doc(cfg(feature = "server")))]
    pub use turbomcp_server::{
        Audio, CallToolContext, CancelledContext, CompleteContext, Elicited, GetPromptContext,
        Image, InitializeContext, IntoServerBuilder, Json, ListPromptsContext,
        ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, McpServerCore,
        Params, ReadResourceContext, ServerBuilder, WithCompletions, WithPrompts, WithResources,
        WithTools,
    };
    pub use turbomcp_service::ProtocolError;
    pub use turbomcp_service::io::stdio;

    #[cfg(feature = "server")]
    #[cfg_attr(docsrs, doc(cfg(feature = "server")))]
    pub use turbomcp_macros::{
        completion, mcp_header, on_cancelled, on_initialize, prompt, resource, server, tool,
    };
}
