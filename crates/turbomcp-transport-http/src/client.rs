//! The Streamable HTTP client transport (feature `http-client`).
//!
//! Streamable HTTP is request-scoped — each JSON-RPC request is its own POST —
//! yet the [`Connection`](turbomcp_client::Connection) actor wants the persistent
//! [`Transport`] `send`/`recv` shape. This transport bridges the two: `send`
//! fires a POST in a spawned task whose response feeds the inbound channel
//! that `recv` drains. A JSON body or SSE event can carry a batch only on
//! `2025-03-26`. The pump checks each response against the POST that carried
//! it. The standalone GET delivers only server requests and notifications.
//!
//! A stateful session's `Mcp-Session-Id` is replayed on subsequent requests.
//! A transport failure on a POST becomes an error for the waiting caller.
//! Malformed batch members use [`Transport::invalid_frame`] so the client can
//! handle the error and continue with the other members.
//!
//! ## Cancellation
//!
//! Cancelling a call aborts its POST. On `2026-07-28` this disconnect signals
//! cancellation to the server. Stateful revisions also receive an explicit
//! `notifications/cancelled` notification.

use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use tokio::sync::{mpsc, watch};
use turbomcp_core::{
    CancellationToken, Extensions, InvalidFrame, JsonRpcError, JsonRpcMessage, JsonRpcRequest,
    JsonRpcResponse, ProtocolVersion, RequestId,
};
use turbomcp_protocol::methods::{notification, request};
use turbomcp_service::spi::mcp_headers;
use turbomcp_service::{HttpFailure, ParamHeaders, Transport, TransportFailure, WireVersion};

use crate::bearer::{BearerSource, RequestAuthorization, Zeroizing, cleartext_remote};
use crate::headers;

mod server_card;
pub use server_card::{FetchedCard, fetch_server_card, fetch_server_card_with};

/// Failures specific to the HTTP client transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HttpClientError {
    /// One malformed member of an otherwise well-framed JSON-RPC batch.
    /// The next receive continues with the following member.
    #[error("invalid batch member: {0}")]
    InvalidFrame(InvalidFrame),
    /// The transport's inbound channel closed (connection torn down).
    #[error("http client transport closed")]
    Closed,
    /// The underlying HTTP client could not be built.
    #[error("http client build failed: {0}")]
    Build(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A caller-supplied header is one the protocol owns (`Mcp-*`); the
    /// transport sets those itself.
    #[error("`{0}` is a protocol header; the transport sets it")]
    ReservedHeader(String),
    /// A credential (a bearer token, or an `Authorization` header given to
    /// [`HttpClientTransport::with_headers`]) would go over cleartext
    /// `http://` to a host other than this machine. See
    /// [`HttpClientTransport::with_cleartext_bearer_allowed`].
    #[error(
        "refusing to send a credential over cleartext http to {0}: use https, \
         or with_cleartext_bearer_allowed() for a network you trust"
    )]
    CleartextBearer(String),
    /// A Server Card could not be fetched or is not a valid card.
    #[error("server card: {0}")]
    ServerCard(String),
}

/// A request's share of [`HttpClientLimits::max_posts`], held from admission
/// until its answer is handed over (`None` for notifications and responses,
/// which aren't counted).
type Slot = Option<tokio::sync::OwnedSemaphorePermit>;

/// Why a POST's pump stopped without delivering its response.
enum PumpFailure {
    /// The request failed: network, HTTP status, decode.
    Failed(String),
    /// A non-2xx HTTP response with structured failure metadata.
    Http(Box<HttpFailure>),
    /// The response stream ended before the response arrived.
    StreamLost,
    /// A malformed batch/response frame belonging to this request.
    InvalidFrame(Box<InvalidFrame>),
}

impl From<String> for PumpFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for PumpFailure {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

mod pump;
mod session;
mod sse;

#[cfg(fuzzing)]
pub use pump::fuzz_sse;
use pump::{
    bounded_body, cancelled_request_id, post_and_pump, pump_direct, resolve_protocol_version,
};
use session::{SessionReplay, is_event_stream, recover_session};

/// How long to wait before re-opening the standalone stream when the server
/// sends no `retry:` of its own.
const DEFAULT_SSE_RETRY: Duration = Duration::from_secs(1);

/// The shortest reconnect delay a server's `retry:` can set. Waiting longer
/// than the server asks still respects the field ("wait the given number of
/// milliseconds before attempting to reconnect"); `retry: 0` otherwise turned
/// each reconnect, and each refused one, into a busy loop of GETs.
const MIN_SSE_RETRY: Duration = Duration::from_millis(100);

/// How far refusal backoff grows the standalone stream's reconnect delay. A
/// server `retry` longer than this is waited out as given, never shortened:
/// that would reconnect earlier than the server permits.
const MAX_SSE_RETRY: Duration = Duration::from_secs(30);

/// How long the handshake waits for the standalone stream to be established
/// before giving up on it and proceeding. Generous next to a loopback round
/// trip, and only ever paid once per connection.
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// A frame for the client and the request whose stream carried it.
type Inbound = (Result<JsonRpcMessage, InvalidFrame>, Option<RequestId>);

/// HTTP transport resource budgets. Applied before connecting the transport.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HttpClientLimits {
    /// Maximum concurrent POSTs, including their response streams.
    /// Clamped to 1 through Tokio’s maximum semaphore capacity.
    pub max_posts: usize,
    /// Maximum JSON response body or individual SSE event in bytes.
    pub max_response_bytes: usize,
    /// Maximum non-2xx HTTP error response body size in bytes (default 64 KiB).
    pub max_error_response_bytes: usize,
    /// Deadline for a non-streaming response body, and for the whole POST of
    /// a notification or a response, which nobody waits on.
    pub body_timeout: Duration,
    /// Deadline for receiving HTTP response headers on GET/resume/restore and
    /// Server Card fetches (default 30 s).
    pub header_timeout: Duration,
    /// Optional idle timeout between SSE events on streaming responses and the
    /// standalone GET stream (`None` by default so silent long-running calls
    /// are not aborted unless configured).
    pub sse_idle_timeout: Option<Duration>,
}
impl Default for HttpClientLimits {
    fn default() -> Self {
        Self {
            max_posts: 1024,
            // The same ceiling stdio uses for a line: a screenshot or a large
            // `resources/read` works over one transport and failed at 1 MiB on
            // the other.
            max_response_bytes: 64 * 1024 * 1024,
            max_error_response_bytes: 64 * 1024,
            body_timeout: Duration::from_secs(30),
            header_timeout: Duration::from_secs(30),
            sse_idle_timeout: None,
        }
    }
}

/// Lock-free storage for the active negotiated MCP protocol version.
///
/// Known [`ProtocolVersion`] revisions are encoded into a single [`AtomicU8`]
/// so steady-state POSTs read and confirm the version with zero mutex locks
/// and zero `String` allocations. Unknown revision strings fall back to a
/// mutex only when actually observed.
pub(super) struct VersionSlot {
    known: AtomicU8,
    custom: Mutex<Option<String>>,
}

const VER_NONE: u8 = 0;
const VER_2024_11_05: u8 = 1;
const VER_2025_03_26: u8 = 2;
const VER_2025_06_18: u8 = 3;
const VER_2025_11_25: u8 = 4;
const VER_2026_07_28: u8 = 5;
const VER_CUSTOM: u8 = 6;

impl VersionSlot {
    pub(super) fn new() -> Self {
        Self {
            known: AtomicU8::new(VER_NONE),
            custom: Mutex::new(None),
        }
    }

    fn known_code(v: &str) -> Option<(u8, &'static str)> {
        match v {
            "2024-11-05" => Some((VER_2024_11_05, "2024-11-05")),
            "2025-03-26" => Some((VER_2025_03_26, "2025-03-26")),
            "2025-06-18" => Some((VER_2025_06_18, "2025-06-18")),
            "2025-11-25" => Some((VER_2025_11_25, "2025-11-25")),
            "2026-07-28" => Some((VER_2026_07_28, "2026-07-28")),
            _ => None,
        }
    }

    pub(super) fn get(&self) -> Option<Cow<'static, str>> {
        match self.known.load(Ordering::Acquire) {
            VER_NONE => None,
            VER_2024_11_05 => Some(Cow::Borrowed("2024-11-05")),
            VER_2025_03_26 => Some(Cow::Borrowed("2025-03-26")),
            VER_2025_06_18 => Some(Cow::Borrowed("2025-06-18")),
            VER_2025_11_25 => Some(Cow::Borrowed("2025-11-25")),
            VER_2026_07_28 => Some(Cow::Borrowed("2026-07-28")),
            _ => self.custom.lock().clone().map(Cow::Owned),
        }
    }

    pub(super) fn set_str(&self, v: &str) -> Cow<'static, str> {
        if let Some((code, static_v)) = Self::known_code(v) {
            if self.known.load(Ordering::Acquire) != code {
                self.known.store(code, Ordering::Release);
            }
            Cow::Borrowed(static_v)
        } else {
            *self.custom.lock() = Some(v.to_owned());
            self.known.store(VER_CUSTOM, Ordering::Release);
            Cow::Owned(v.to_owned())
        }
    }

    pub(super) fn set_protocol_version(&self, v: &ProtocolVersion) -> Cow<'static, str> {
        self.set_str(v.as_str())
    }

    pub(super) fn clear(&self) {
        if self.known.swap(VER_NONE, Ordering::AcqRel) == VER_CUSTOM {
            *self.custom.lock() = None;
        }
    }

    /// True when the remembered version is unset or `2026-07-28` (where closing
    /// the POST response stream is the cancellation signal).
    pub(super) fn is_draft_or_unset(&self) -> bool {
        matches!(
            self.known.load(Ordering::Acquire),
            VER_NONE | VER_2026_07_28
        )
    }

    /// True when the remembered version is stateful (not `2026-07-28`).
    pub(super) fn is_stateful(&self) -> bool {
        match self.known.load(Ordering::Acquire) {
            VER_NONE | VER_2026_07_28 => false,
            VER_2024_11_05 | VER_2025_03_26 | VER_2025_06_18 | VER_2025_11_25 => true,
            _ => self
                .custom
                .lock()
                .as_deref()
                .is_some_and(|v| ProtocolVersion::from_wire(v).is_stateful()),
        }
    }
}

/// Per-request transport failure metadata, guarded by an [`AtomicUsize`] count
/// so the steady-state success path skips the mutex completely.
#[derive(Default)]
pub(super) struct FailureMap {
    map: Mutex<HashMap<RequestId, TransportFailure>>,
    count: AtomicUsize,
}

impl FailureMap {
    pub(super) fn insert(&self, id: RequestId, failure: TransportFailure) {
        let mut map = self.map.lock();
        if map.insert(id, failure).is_none() {
            self.count.fetch_add(1, Ordering::Release);
        }
    }

    pub(super) fn remove(&self, id: &RequestId) -> Option<TransportFailure> {
        if self.count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let removed = self.map.lock().remove(id);
        if removed.is_some() {
            self.count.fetch_sub(1, Ordering::Release);
        }
        removed
    }
}

/// Whether `method` mutates legacy session state that must be replayed after
/// session recovery. Guarding `replay.lock()` behind this avoids touching the
/// mutex on `tools/call` and other hot-path requests.
pub(super) fn is_replayable_method(method: &str) -> bool {
    matches!(
        method,
        request::LOGGING_SET_LEVEL | request::RESOURCES_SUBSCRIBE | request::RESOURCES_UNSUBSCRIBE
    )
}

/// Shared state for the spawned POST tasks: the HTTP client, target URL, the
/// captured session id, the last negotiated protocol version, and the inbound
/// delivery channel.
struct Shared {
    http: reqwest::Client,
    limits: HttpClientLimits,
    url: String,
    #[cfg(unix)]
    unix_socket: Option<std::path::PathBuf>,
    session: Mutex<Option<String>>,
    /// The `initialize` frame this connection handshook with, kept so an
    /// expired session can be replaced the way the spec requires: a *new*
    /// `InitializeRequest` with no session id attached. Replaying the original
    /// re-negotiates identically, so the typed client's cached view of the
    /// handshake stays true.
    handshake: Mutex<Option<JsonRpcMessage>>,
    /// Serializes session recovery. Several POSTs can be in flight against one
    /// expired session and all of them 404; each re-handshaking independently
    /// would mint a session per concurrent request, leaving every one but the
    /// last talking to a session the server has already replaced.
    recovery: tokio::sync::Mutex<()>,
    /// What the session holds beyond the handshake, to set up again on a
    /// replacement session.
    replay: Mutex<SessionReplay>,
    /// The negotiated protocol version last seen on an outbound signal —
    /// the `MCP-Protocol-Version` header fallback for messages that carry no
    /// signal of their own (responses to server requests, notifications).
    version: VersionSlot,
    /// Frames for the client, each with the request whose stream carried
    /// it (`None` for the standalone stream and synthesized answers).
    inbound_tx: mpsc::Sender<Inbound>,
    /// The server's requests to the client not answered yet, each with the
    /// session it came from (see [`Shared::deliver`]). A replaced session
    /// takes its requests with it: an id is unique only within a session,
    /// so an answer the dead one asked for would answer, in the new one,
    /// whatever request has that id there.
    asked: Mutex<HashMap<RequestId, Option<String>>>,
    /// Whether the standalone server→client stream ([`listen`]) has been
    /// started. One per connection, however many POSTs race to trigger it.
    listening: AtomicBool,
    /// Where the `Authorization` header comes from, when the server wants one.
    bearer: Option<Arc<dyn BearerSource>>,
    /// Whether a bearer token may go over cleartext `http://` to a remote host.
    cleartext_bearer: bool,
    /// Whether [`HttpClientTransport::with_headers`] set an `Authorization`
    /// header, which is a credential like a bearer token.
    header_credential: bool,
    /// The POST behind each in-flight request, so a cancellation can drop the
    /// one it names. Every task clears its own entry on the way out, so this
    /// holds only genuinely in-flight requests.
    posts: Mutex<HashMap<RequestId, CancellationToken>>,
    /// Why a request's POST failed, for the connection to read when the
    /// synthesized error response for it arrives.
    failures: FailureMap,
    shutdown: CancellationToken,
    tasks: tokio_util::task::TaskTracker,
    permits: Arc<tokio::sync::Semaphore>,
    /// Flips true once [`listen`] has an answer from the server. The handshake
    /// waits on it so a caller never holds a client whose server has nowhere to
    /// push (see [`await_stream_ready`]).
    stream_ready: watch::Sender<bool>,
    /// Incremented whenever `session` rotates during session recovery so the
    /// standalone `GET` stream immediately reconnects on the new session.
    session_changed: watch::Sender<u64>,
}

/// How many of the server's unanswered requests [`Shared::asked`] tracks. The
/// client holds far fewer at once; past it, a request goes untracked.
const MAX_ASKED: usize = 1024;

impl Shared {
    /// Hand `frame` to the client, noting a server request under the session
    /// it arrived on. `false`: the client is gone.
    async fn deliver(
        &self,
        frame: Result<JsonRpcMessage, InvalidFrame>,
        related: Option<RequestId>,
    ) -> bool {
        let asked_id = match &frame {
            Ok(JsonRpcMessage::Request(r)) => Some(&r.id),
            Err(bad) if !bad.is_response => bad.id.as_ref(),
            _ => None,
        };
        if let Some(id) = asked_id {
            let session = self.session.lock().clone();
            let mut asked = self.asked.lock();
            if asked.len() < MAX_ASKED || asked.contains_key(id) {
                asked.insert(id.clone(), session);
            }
        }
        self.inbound_tx.send((frame, related)).await.is_ok()
    }

    /// Whether the client's answer to the server's request `id` may go out:
    /// not if the request came from a session since replaced.
    fn answerable(&self, id: &RequestId) -> bool {
        let Some(from) = self.asked.lock().remove(id) else {
            return true;
        };
        from == *self.session.lock()
    }

    /// The session `dead` is gone: cancel, for the client, every request it
    /// asked and the client hasn't answered, so their handlers stop and the
    /// ids are free for the next session's. The entries stay, so an answer
    /// already on its way is still known to be the dead session's; ones from
    /// older sessions go.
    async fn forget_session(&self, dead: Option<&str>) {
        let orphaned: Vec<RequestId> = {
            let mut asked = self.asked.lock();
            asked.retain(|_, from| from.as_deref() == dead);
            asked.keys().cloned().collect()
        };
        for id in orphaned {
            let cancelled = turbomcp_core::JsonRpcNotification::new(
                notification::CANCELLED,
                Some(serde_json::json!({ "requestId": id, "reason": "the session ended" })),
            );
            if self
                .inbound_tx
                .send((Ok(cancelled.into()), None))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    /// Drop the POST carrying `id`, closing its response stream. That is what a
    /// server reads as cancellation on this transport. A request that already
    /// finished has no entry, which is the "cancelled too late" race the spec
    /// requires both sides to tolerate.
    fn abort_post(&self, id: &RequestId) {
        self.failures.remove(id);
        if let Some(token) = self.posts.lock().remove(id) {
            token.cancel();
        }
    }

    /// Deregister a finished POST.
    fn finish_post(&self, id: &RequestId) {
        self.posts.lock().remove(id);
    }

    /// Attach `Authorization` (and optional `DPoP` proof) when available.
    async fn authorize(
        &self,
        method: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String> {
        match &self.bearer {
            Some(source) => match source.authorize_request(method, &self.url).await {
                Some(auth) => apply_request_auth(req, &auth),
                None => Ok(req),
            },
            None => Ok(req),
        }
    }
}

/// Boxed future returned by [`HttpDirectRequester::try_send_direct`].
pub type DirectHttpFuture<'a> = Pin<
    Box<dyn Future<Output = Result<(JsonRpcResponse, Extensions), HttpClientError>> + Send + 'a>,
>;

/// Configuration builder for [`HttpClientTransport`], supporting both TCP
/// HTTP(S) URLs and Unix domain sockets (`#[cfg(unix)]`).
#[derive(Clone, Debug)]
pub struct HttpClientConfig {
    url: String,
    limits: HttpClientLimits,
    headers: reqwest::header::HeaderMap,
    cleartext_bearer: bool,
    #[cfg(unix)]
    unix_socket: Option<std::path::PathBuf>,
}

impl HttpClientConfig {
    /// Target a Streamable HTTP MCP endpoint at `url`.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            limits: HttpClientLimits::default(),
            headers: reqwest::header::HeaderMap::new(),
            cleartext_bearer: false,
            #[cfg(unix)]
            unix_socket: None,
        }
    }

    /// Target a Streamable HTTP MCP server listening on a Unix domain socket
    /// at filesystem `path` (default endpoint path `/mcp`, host `localhost`).
    ///
    /// Use [`with_path`](Self::with_path) to target a custom endpoint path
    /// (for example `"/api/mcp"`).
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    #[must_use]
    pub fn unix_socket(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            url: "http://localhost/mcp".to_owned(),
            limits: HttpClientLimits::default(),
            headers: reqwest::header::HeaderMap::new(),
            cleartext_bearer: false,
            unix_socket: Some(path.into()),
        }
    }

    /// Override the HTTP request path when targeting a Unix domain socket or
    /// HTTP endpoint (e.g. `"/api/mcp"`).
    #[must_use]
    pub fn with_path(mut self, path: impl AsRef<str>) -> Self {
        let path = path.as_ref();
        let normalized = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        if let Ok(mut parsed) = reqwest::Url::parse(&self.url) {
            parsed.set_path(&normalized);
            self.url = parsed.into();
        }
        self
    }

    /// Override the target URL (useful when customizing the `Host` header
    /// sent over a Unix domain socket).
    #[must_use]
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// Configure transport resource budgets.
    #[must_use]
    pub fn with_limits(mut self, limits: HttpClientLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Attach default HTTP headers to every request.
    #[must_use]
    pub fn with_headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    /// Allow sending bearer/authorization credentials over remote cleartext
    /// `http://`.
    #[must_use]
    pub fn with_cleartext_bearer_allowed(mut self) -> Self {
        self.cleartext_bearer = true;
        self
    }

    /// Build an [`HttpClientTransport`] from this configuration.
    ///
    /// # Errors
    /// [`HttpClientError::ReservedHeader`] if `headers` contains an `Mcp-*`
    /// header, or [`HttpClientError::Build`] if the underlying HTTP client
    /// fails to initialize.
    pub fn build(self) -> Result<HttpClientTransport, HttpClientError> {
        HttpClientTransport::from_config(self)
    }
}

/// Concurrent direct-dispatch handle for [`HttpClientTransport`].
///
/// Obtained via [`HttpClientTransport::direct_requester`]. Executes independent
/// JSON-RPC request/response HTTP POSTs directly on the caller's Tokio task —
/// sharing session state, bearer auth, protocol version, replay recording, and
/// SSE stream routing with the owning transport — without serializing through
/// a single connection actor or spawning a per-request background task.
///
/// Dropping an in-flight [`send_request`](Self::send_request) future drops its
/// underlying HTTP request/SSE body directly, providing immediate cancellation
/// on `2026-07-28`.
#[derive(Clone)]
pub struct HttpDirectRequester {
    shared: Arc<Shared>,
}

impl fmt::Debug for HttpDirectRequester {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpDirectRequester")
            .field("url", &self.shared.url)
            .field("authenticated", &self.shared.bearer.is_some())
            .finish_non_exhaustive()
    }
}

impl HttpDirectRequester {
    /// Whether `request` can be executed directly on the caller's task.
    ///
    /// Long-lived `subscriptions/listen` streams have no JSON-RPC response and
    /// remain on the transport's streaming `send_with` path.
    #[must_use]
    pub fn supports_request(request: &JsonRpcRequest) -> bool {
        request.method != request::SUBSCRIPTIONS_LISTEN
    }

    /// Execute `request` directly on the caller's task, returning its
    /// [`JsonRpcResponse`] and any transport metadata (such as
    /// [`TransportFailure`]) without hopping through the transport's inbound
    /// queue.
    ///
    /// Mid-flight server→client notifications and requests arriving on a
    /// POST's SSE stream are still delivered to the transport's inbound stream
    /// so the connection actor dispatches them normally.
    ///
    /// # Errors
    /// [`HttpClientError::CleartextBearer`], [`HttpClientError::Closed`], or
    /// [`HttpClientError::InvalidFrame`] for a malformed response frame.
    pub async fn send_request(
        &self,
        request: &JsonRpcRequest,
        facts: &Extensions,
    ) -> Result<(JsonRpcResponse, Extensions), HttpClientError> {
        if self.shared.shutdown.is_cancelled() {
            return Err(HttpClientError::Closed);
        }
        if (self.shared.bearer.is_some() || self.shared.header_credential)
            && !self.shared.cleartext_bearer
            && let Some(host) = cleartext_remote(&self.shared.url)
        {
            return Err(HttpClientError::CleartextBearer(host));
        }

        let msg = JsonRpcMessage::Request(request.clone());
        if request.method == request::INITIALIZE {
            *self.shared.handshake.lock() = Some(msg.clone());
        }
        if is_replayable_method(&request.method) {
            self.shared
                .replay
                .lock()
                .record(&request.method, request.params.as_ref());
        }

        let version = resolve_protocol_version(
            &msg,
            facts.get::<WireVersion>().map(|v| v.0.clone()),
            &self.shared,
        );
        let mirrors = facts.get::<ParamHeaders>().cloned().unwrap_or_default();

        let Ok(permit) = Arc::clone(&self.shared.permits).try_acquire_owned() else {
            let refused = JsonRpcResponse::error(
                request.id.clone(),
                JsonRpcError {
                    code: turbomcp_core::codes::SERVER_ERROR,
                    message: format!(
                        "too many concurrent requests on this HTTP client (max_posts = {})",
                        self.shared.limits.max_posts
                    ),
                    data: None,
                },
            );
            return Ok((refused, Extensions::new()));
        };
        let mut slot: Slot = Some(permit);
        let shutdown = self.shared.shutdown.clone();
        let outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => return Err(HttpClientError::Closed),
            res = pump_direct(&self.shared, msg, version, mirrors, &mut slot) => res,
        };
        drop(slot);

        match outcome {
            Ok(response) => Ok((response, Extensions::new())),
            Err(PumpFailure::InvalidFrame(bad)) => Err(HttpClientError::InvalidFrame(*bad)),
            Err(PumpFailure::Http(http_failure)) => {
                let message = http_failure.message.clone();
                let mut ext = Extensions::new();
                ext.insert(TransportFailure::Http(*http_failure));
                let resp = JsonRpcResponse::error(
                    request.id.clone(),
                    JsonRpcError {
                        code: turbomcp_core::codes::SERVER_ERROR,
                        message,
                        data: None,
                    },
                );
                Ok((resp, ext))
            }
            Err(PumpFailure::StreamLost) => {
                let mut ext = Extensions::new();
                ext.insert(TransportFailure::StreamLost);
                let resp = JsonRpcResponse::error(
                    request.id.clone(),
                    JsonRpcError {
                        code: turbomcp_core::codes::SERVER_ERROR,
                        message: TransportFailure::StreamLost.to_string(),
                        data: None,
                    },
                );
                Ok((resp, ext))
            }
            Err(PumpFailure::Failed(message)) => {
                let resp = JsonRpcResponse::error(
                    request.id.clone(),
                    JsonRpcError {
                        code: turbomcp_core::codes::SERVER_ERROR,
                        message,
                        data: None,
                    },
                );
                Ok((resp, Extensions::new()))
            }
        }
    }

    /// Execute `request` directly if [`supports_request`](Self::supports_request)
    /// is true, returning `None` for requests that must stay on the actor path.
    #[must_use]
    pub fn try_send_direct<'a>(
        &'a self,
        request: &'a JsonRpcRequest,
        facts: &'a Extensions,
    ) -> Option<DirectHttpFuture<'a>> {
        if !Self::supports_request(request) {
            return None;
        }
        Some(Box::pin(self.send_request(request, facts)))
    }
}

/// A Streamable HTTP transport to a single MCP endpoint URL.
pub struct HttpClientTransport {
    shared: Arc<Shared>,
    inbound_rx: mpsc::Receiver<Inbound>,
}

impl Drop for HttpClientTransport {
    fn drop(&mut self) {
        self.shared.shutdown.cancel();
        self.shared.tasks.close();
    }
}

impl fmt::Debug for HttpClientTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the bearer token, and never the session id: one is a
        // credential outright and the other is a bearer-equivalent handle to
        // an authenticated session (transports spec: session ids MUST be
        // treated as secrets).
        f.debug_struct("HttpClientTransport")
            .field("url", &self.shared.url)
            .field("authenticated", &self.shared.bearer.is_some())
            .field(
                "session",
                &self
                    .shared
                    .session
                    .lock()
                    .as_ref()
                    .map_or("none", |_| "<set>"),
            )
            .field("in_flight_posts", &self.shared.posts.lock().len())
            .finish_non_exhaustive()
    }
}

impl HttpClientTransport {
    /// Build a transport targeting `url` (e.g. `http://127.0.0.1:8080/mcp`).
    ///
    /// # Errors
    /// [`HttpClientError::Build`] if the underlying HTTP client can't be built.
    pub fn new(url: impl Into<String>) -> Result<Self, HttpClientError> {
        Self::from_config(HttpClientConfig::new(url))
    }

    /// Build a transport targeting a Streamable HTTP server listening on a
    /// Unix domain socket at `path`.
    ///
    /// # Errors
    /// [`HttpClientError::Build`] if the underlying HTTP client can't be built.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub fn unix_socket(path: impl Into<std::path::PathBuf>) -> Result<Self, HttpClientError> {
        Self::from_config(HttpClientConfig::unix_socket(path))
    }

    /// Build a transport from an [`HttpClientConfig`].
    ///
    /// # Errors
    /// [`HttpClientError::ReservedHeader`] if configured headers contain an
    /// `Mcp-*` header, or [`HttpClientError::Build`] if the HTTP client fails
    /// to initialize.
    pub fn from_config(mut config: HttpClientConfig) -> Result<Self, HttpClientError> {
        if let Some(reserved) = config
            .headers
            .keys()
            .find(|name| name.as_str().starts_with("mcp-"))
        {
            return Err(HttpClientError::ReservedHeader(reserved.to_string()));
        }
        let header_credential = config.headers.contains_key(reqwest::header::AUTHORIZATION);
        if let reqwest::header::Entry::Occupied(mut credential) =
            config.headers.entry(reqwest::header::AUTHORIZATION)
        {
            credential
                .iter_mut()
                .for_each(|value| value.set_sensitive(true));
        }
        #[cfg(unix)]
        let http = http_client_with_unix_socket(config.headers, config.unix_socket.as_deref())?;
        #[cfg(not(unix))]
        let http = default_http_client(config.headers)?;
        config.limits.max_posts = config
            .limits
            .max_posts
            .clamp(1, tokio::sync::Semaphore::MAX_PERMITS);
        let max_posts = config.limits.max_posts;
        let (inbound_tx, inbound_rx) = mpsc::channel(1024);
        Ok(Self {
            shared: Arc::new(Shared {
                http,
                limits: config.limits,
                url: config.url,
                #[cfg(unix)]
                unix_socket: config.unix_socket,
                session: Mutex::new(None),
                handshake: Mutex::new(None),
                recovery: tokio::sync::Mutex::new(()),
                replay: Mutex::default(),
                version: VersionSlot::new(),
                inbound_tx,
                asked: Mutex::new(HashMap::new()),
                listening: AtomicBool::new(false),
                bearer: None,
                cleartext_bearer: config.cleartext_bearer,
                header_credential,
                posts: Mutex::new(HashMap::new()),
                failures: FailureMap::default(),
                shutdown: CancellationToken::new(),
                tasks: tokio_util::task::TaskTracker::new(),
                permits: Arc::new(tokio::sync::Semaphore::new(max_posts)),
                stream_ready: watch::channel(false).0,
                session_changed: watch::channel(0).0,
            }),
            inbound_rx,
        })
    }

    /// Return a cloneable [`HttpDirectRequester`] sharing this transport's
    /// HTTP client, session state, bearer source, and SSE stream plumbing.
    ///
    /// Call this after applying all builder options (`with_bearer_source`,
    /// `with_limits`, `with_headers`, etc.) and before handing the transport
    /// to a client connection.
    #[must_use]
    pub fn direct_requester(&self) -> HttpDirectRequester {
        HttpDirectRequester {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Send every request through `http` — a client you built with your own
    /// proxy, root certificates, client certificate (mTLS), keepalive or
    /// default headers. The default client follows no redirects, which keeps a
    /// bearer token on the origin it was issued for; build yours the same way.
    ///
    /// # Panics
    /// If the transport is already connected. Call this first.
    #[must_use]
    pub fn with_client(mut self, http: reqwest::Client) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("with_client must be called before the transport is connected")
            .http = http;
        self
    }

    /// Add `headers` to every request this transport sends — POSTs, the
    /// standalone stream, session recovery and the closing `DELETE` — for the
    /// API keys, tenant and routing headers gateways ask for. Replaces any
    /// client given to [`with_client`](Self::with_client).
    ///
    /// An `Authorization` header is how a server that doesn't use bearer
    /// tokens is given its credential (`Basic …`, `Token …`, an API-key
    /// scheme). It's kept out of logs and, like a bearer token, only goes
    /// over `https` or to this machine unless
    /// [`with_cleartext_bearer_allowed`](Self::with_cleartext_bearer_allowed)
    /// says otherwise. A [`with_bearer_source`](Self::with_bearer_source)
    /// token replaces it on the requests it authorizes.
    ///
    /// # Errors
    /// [`HttpClientError::ReservedHeader`] for an `Mcp-*` header, which the
    /// protocol owns, or [`HttpClientError::Build`] if the client cannot be
    /// rebuilt.
    ///
    /// # Panics
    /// If the transport is already connected. Call this first.
    pub fn with_headers(
        self,
        mut headers: reqwest::header::HeaderMap,
    ) -> Result<Self, HttpClientError> {
        if let Some(reserved) = headers
            .keys()
            .find(|name| name.as_str().starts_with("mcp-"))
        {
            return Err(HttpClientError::ReservedHeader(reserved.to_string()));
        }
        let header_credential = headers.contains_key(reqwest::header::AUTHORIZATION);
        if let reqwest::header::Entry::Occupied(mut credential) =
            headers.entry(reqwest::header::AUTHORIZATION)
        {
            credential
                .iter_mut()
                .for_each(|value| value.set_sensitive(true));
        }
        #[cfg(unix)]
        let http = http_client_with_unix_socket(headers, self.shared.unix_socket.as_deref())?;
        #[cfg(not(unix))]
        let http = default_http_client(headers)?;
        let mut this = self.with_client(http);
        Arc::get_mut(&mut this.shared)
            .expect("with_headers must be called before the transport is connected")
            .header_credential = header_credential;
        Ok(this)
    }

    /// Configure budgets before handing the transport to a connection.
    ///
    /// # Panics
    /// If the transport is already connected; set limits before.
    #[must_use]
    pub fn with_limits(mut self, mut limits: HttpClientLimits) -> Self {
        let shared = Arc::get_mut(&mut self.shared).expect("configure limits before connecting");
        limits.max_posts = limits
            .max_posts
            .clamp(1, tokio::sync::Semaphore::MAX_PERMITS);
        shared.permits = Arc::new(tokio::sync::Semaphore::new(limits.max_posts));
        shared.limits = limits;
        self
    }

    /// Present `token` as `Authorization: Bearer …` on every request.
    ///
    /// For a token that changes — the usual case, since OAuth access tokens
    /// expire — use [`with_bearer_source`](Self::with_bearer_source) instead.
    #[must_use]
    pub fn with_bearer(self, token: impl Into<String>) -> Self {
        self.with_bearer_source(Arc::new(Zeroizing::new(token.into())))
    }

    /// Take the `Authorization` credential from `source`, which is consulted
    /// once per request so a refreshed token applies without reconnecting.
    ///
    /// This is the seam between [`turbomcp-auth`'s client OAuth
    /// flow](https://docs.rs/turbomcp-auth) and an authenticated session:
    /// the flow yields a `TokenSet`, and a source over it is what actually
    /// gets those tokens onto the wire.
    ///
    /// # Panics
    /// If another transport clone is mid-request. Call this before connecting.
    ///
    /// The token only goes over `https`, or plain `http` to this machine
    /// (`localhost`, a loopback address): "Implementations MUST follow OAuth
    /// 2.1 Section 1.5", which requires TLS for every request carrying a
    /// token. Anything else is refused at the first request with
    /// [`HttpClientError::CleartextBearer`].
    #[must_use]
    pub fn with_bearer_source(mut self, source: Arc<dyn BearerSource>) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("with_bearer_source must be called before the transport is connected")
            .bearer = Some(source);
        self
    }

    /// Send the bearer token, or an `Authorization` header given to
    /// [`with_headers`](Self::with_headers), over cleartext `http://` to a
    /// remote host too:
    /// for a network whose links you trust (a service mesh that encrypts
    /// beneath the application). Anyone on the path can read and replay the
    /// token otherwise.
    ///
    /// # Panics
    /// If another transport clone is mid-request. Call this before connecting.
    #[must_use]
    pub fn with_cleartext_bearer_allowed(mut self) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("allow_cleartext_bearer must be called before the transport is connected")
            .cleartext_bearer = true;
        self
    }
}

/// Read the `DPoP-Nonce` header value from a response, if valid UTF-8.
fn dpop_nonce(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(&headers::DPOP_NONCE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Apply `Authorization` and optional `DPoP` headers to `req`, marking both
/// sensitive so they are scrubbed from debug/tracing output.
fn apply_request_auth(
    mut req: reqwest::RequestBuilder,
    auth: &RequestAuthorization,
) -> Result<reqwest::RequestBuilder, String> {
    let mut auth_value = reqwest::header::HeaderValue::from_str(auth.authorization.as_str())
        .map_err(|_| "invalid Authorization header value".to_owned())?;
    auth_value.set_sensitive(true);
    req = req.header(reqwest::header::AUTHORIZATION, auth_value);
    if let Some(proof) = &auth.dpop_proof {
        let mut dpop_value = reqwest::header::HeaderValue::from_str(proof.as_str())
            .map_err(|_| "invalid DPoP proof header value".to_owned())?;
        dpop_value.set_sensitive(true);
        req = req.header(headers::DPOP, dpop_value);
    }
    Ok(req)
}

/// Every `WWW-Authenticate` line of a response as one value, joined with
/// `", "` as RFC 9110 combines a repeated header: a server may send `Basic`
/// on one line and `Bearer` on the next, and reading only the first missed
/// the challenge that mattered.
fn www_authenticate(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let lines: Vec<&str> = headers
        .get_all("www-authenticate")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!lines.is_empty()).then(|| lines.join(", "))
}

/// The client [`HttpClientTransport::new`] uses: same-origin `307`/`308`
/// redirects only (see [`same_origin_redirects`]) and a bounded connect.
fn default_http_client(
    headers: reqwest::header::HeaderMap,
) -> Result<reqwest::Client, HttpClientError> {
    reqwest::Client::builder()
        .redirect(same_origin_redirects())
        .connect_timeout(Duration::from_secs(10))
        .default_headers(headers)
        .build()
        .map_err(|e| HttpClientError::Build(Box::new(e)))
}

#[cfg(unix)]
fn http_client_with_unix_socket(
    headers: reqwest::header::HeaderMap,
    unix_socket: Option<&std::path::Path>,
) -> Result<reqwest::Client, HttpClientError> {
    let mut builder = reqwest::Client::builder()
        .redirect(same_origin_redirects())
        .connect_timeout(Duration::from_secs(10))
        .default_headers(headers);
    if let Some(path) = unix_socket {
        if path.to_str().is_some_and(|s| s.starts_with('@')) {
            return Err(HttpClientError::Build(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "abstract Unix socket names (`@name`) are not supported by reqwest's UDS connector; use a filesystem socket path",
            ))));
        }
        builder = builder.unix_socket(path);
    }
    builder
        .build()
        .map_err(|e| HttpClientError::Build(Box::new(e)))
}

/// Follow a `307` or `308` to the same origin, at most a few times, and no
/// other redirect.
///
/// Those two keep the method and body, so a `POST` arrives as it was sent,
/// and on the same origin the bearer token stays where it belongs. A server
/// mounted behind a slash redirect (`/mcp` to `/mcp/`, as Starlette-based
/// servers answer) failed every request with "http status 307" when no
/// redirect was followed. A redirect to another origin, or one that turns a
/// `POST` into a `GET` (`301`, `302`, `303`), comes back to the caller as the
/// status it is.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    const MAX_REDIRECTS: usize = 5;
    reqwest::redirect::Policy::custom(|attempt| {
        let keeps_request = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .last()
            .is_some_and(|from| from.origin() == attempt.url().origin());
        if keeps_request && same_origin && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

impl Transport for HttpClientTransport {
    type Error = HttpClientError;

    /// Streamable HTTP: the negotiated version becomes
    /// `MCP-Protocol-Version` and the `#[mcp_header]` mirrors become
    /// `Mcp-Param-*`. Without a bearer source the connection has one
    /// principal (none); a bearer source may hand out different principals'
    /// tokens, so the client then keeps only results the server marked
    /// `cacheScope: "public"`.
    fn capabilities(&self) -> turbomcp_service::TransportCapabilities {
        let mut caps = turbomcp_service::TransportCapabilities::new().with_streamable_http();
        if self.shared.bearer.is_some() {
            caps = caps.with_shared_principal();
        }
        #[cfg(unix)]
        if let Some(path) = &self.shared.unix_socket {
            let mut facts = turbomcp_service::NetworkFacts::http(None);
            facts.transport = "unix";
            caps = caps.with_network(facts.with_peer(path.display().to_string(), None));
            return caps;
        }
        if let Ok(url) = reqwest::Url::parse(&self.shared.url) {
            let facts = turbomcp_service::NetworkFacts::http(None);
            caps = caps.with_network(match url.host_str() {
                Some(host) => facts.with_peer(host, url.port_or_known_default()),
                None => facts,
            });
        }
        caps
    }

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        self.send_with(msg, Extensions::new()).await
    }

    async fn send_with(
        &mut self,
        msg: JsonRpcMessage,
        facts: Extensions,
    ) -> Result<(), Self::Error> {
        // Dropping the POST stops this client waiting on either wire. Whether
        // that also *cancels* is where the two revisions disagree, and the
        // disagreement is explicit on both sides:
        //
        // - `2026-07-28` Streamable HTTP: "closing the SSE response stream is
        //   itself the cancellation signal and no `notifications/cancelled`
        //   message is expected." Sending one anyway is a notification the
        //   revision does not define over this transport.
        // - `2025-11-25`: "Disconnection SHOULD NOT be interpreted as the
        //   client cancelling its request." Dropping the POST cancels nothing
        //   there, so the notification has to go out or the server keeps
        //   working on an answer no one will read.
        if let JsonRpcMessage::Notification(n) = &msg
            && n.method == notification::CANCELLED
            && let Some(id) = cancelled_request_id(n.params.as_ref())
        {
            self.shared.abort_post(&id);
            if self.shared.version.is_draft_or_unset() {
                return Ok(());
            }
        }
        if (self.shared.bearer.is_some() || self.shared.header_credential)
            && !self.shared.cleartext_bearer
            && let Some(host) = cleartext_remote(&self.shared.url)
        {
            return Err(HttpClientError::CleartextBearer(host));
        }
        if let JsonRpcMessage::Response(r) = &msg
            && let Some(id) = &r.id
            && !self.shared.answerable(id)
        {
            tracing::debug!(id = ?id, "an answer to a request from a replaced session; dropped");
            return Ok(());
        }
        // Remember the handshake so an expired session can be re-established
        // without the typed client above having to know sessions exist.
        if let JsonRpcMessage::Request(r) = &msg
            && r.method == request::INITIALIZE
        {
            *self.shared.handshake.lock() = Some(msg.clone());
        }
        if let JsonRpcMessage::Request(r) = &msg
            && is_replayable_method(&r.method)
        {
            self.shared
                .replay
                .lock()
                .record(&r.method, r.params.as_ref());
        }

        // Learn the negotiated version here, in send order, not in the spawned
        // task: a task that has not run yet has not recorded it, so a DELETE
        // straight after the handshake, or a request racing the `initialized`
        // notification, went out without the version it was owed.
        let version = resolve_protocol_version(
            &msg,
            facts.get::<WireVersion>().map(|v| v.0.clone()),
            &self.shared,
        );
        let mirrors = facts.get::<ParamHeaders>().cloned().unwrap_or_default();

        // POST and pump the response in the background so the driver can keep
        // sending; HTTP requests are independent and may run concurrently.
        let shared = Arc::clone(&self.shared);
        // Registered *before* the task exists, so a POST that finishes
        // instantly cannot have its entry outlive it — the task clears the
        // entry itself, and can only run after this insert.
        let cancel = match &msg {
            JsonRpcMessage::Request(r) => {
                let token = CancellationToken::new();
                shared.posts.lock().insert(r.id.clone(), token.clone());
                Some((r.id.clone(), token))
            }
            _ => None,
        };
        // Admission fails the one request that did not fit, never the
        // connection: treating it as a transport failure used to end the whole
        // client, and every in-flight call with it. Notifications and responses
        // are small and have no one waiting, so they are not held to the cap.
        // Nor is a `subscriptions/listen`: its POST is a stream that lives as
        // long as the subscription, and holding a slot for each let a few
        // subscriptions starve every ordinary call under a small `max_posts`.
        let subscription =
            matches!(&msg, JsonRpcMessage::Request(r) if r.method == request::SUBSCRIPTIONS_LISTEN);
        let admitted = if subscription {
            Ok(None)
        } else {
            Arc::clone(&shared.permits).try_acquire_owned().map(Some)
        };
        let permit = match admitted {
            Ok(permit) => permit,
            Err(_) => match cancel {
                None => None,
                Some((id, _)) => {
                    shared.finish_post(&id);
                    let refused = JsonRpcResponse::error(
                        id,
                        JsonRpcError {
                            code: turbomcp_core::codes::SERVER_ERROR,
                            message: format!(
                                "too many concurrent requests on this HTTP client (max_posts = {})",
                                shared.limits.max_posts
                            ),
                            data: None,
                        },
                    );
                    // Never await `inbound_tx.send` inside `send_with`: the
                    // client `Connection::actor` is the sole consumer of
                    // `inbound_rx` and calls `send_with` inline, so blocking
                    // here would self-deadlock when `inbound_tx` is full.
                    let msg = (Ok(JsonRpcMessage::Response(refused)), None);
                    if let Err(mpsc::error::TrySendError::Full(msg)) =
                        shared.inbound_tx.try_send(msg)
                    {
                        let tx = shared.inbound_tx.clone();
                        self.shared.tasks.spawn(async move {
                            let _ = tx.send(msg).await;
                        });
                    }
                    return Ok(());
                }
            },
        };
        let shutdown = shared.shutdown.clone();
        // A notification or response has nobody waiting on it, and the
        // server answers it `202` with no body. One the server never answers
        // used to hold its task and connection for the transport's life.
        let deadline = cancel.is_none().then_some(shared.limits.body_timeout);
        self.shared.tasks.spawn(async move {
            let posting = post_and_pump(shared, msg, version, mirrors, cancel, permit);
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = async {
                    match deadline {
                        Some(deadline) => {
                            if tokio::time::timeout(deadline, posting).await.is_err() {
                                tracing::debug!("a notification or response POST went unanswered; dropped");
                            }
                        }
                        None => posting.await,
                    }
                } => {}
            }
        });
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        // Delegate to `recv_with` so per-request failure entries are always
        // drained rather than leaking when a caller uses `recv()`.
        self.recv_with().await.map(|opt| opt.map(|(msg, _)| msg))
    }

    fn invalid_frame(error: Self::Error) -> Result<InvalidFrame, Self::Error> {
        match error {
            HttpClientError::InvalidFrame(frame) => Ok(frame),
            other => Err(other),
        }
    }

    async fn recv_with(&mut self) -> Result<Option<(JsonRpcMessage, Extensions)>, Self::Error> {
        self.inbound_rx
            .recv()
            .await
            .map(|(msg, related)| {
                let msg = msg.map_err(HttpClientError::InvalidFrame)?;
                let mut facts = Extensions::new();
                if let Some(id) = related {
                    facts.insert(turbomcp_service::RelatedRequest(id));
                }
                // An error this transport answered itself carries what it saw
                // (the HTTP status, a lost stream) beside it. Skip the map
                // entirely on successful responses (and when no failures are
                // tracked).
                if let JsonRpcMessage::Response(response) = &msg
                    && response.error.is_some()
                    && let Some(id) = &response.id
                    && let Some(failure) = self.shared.failures.remove(id)
                {
                    facts.insert(failure);
                }
                Ok((msg, facts))
            })
            .transpose()
    }

    async fn close(self) -> Result<(), Self::Error> {
        self.shared.shutdown.cancel();
        self.shared.tasks.close();
        self.shared.tasks.wait().await;
        // Best-effort session termination (the spec's explicit DELETE), gated
        // strictly on a stateful negotiated version (`2026-07-28` has no
        // sessions and forbids `DELETE`).
        let version = self.shared.version.get();
        let is_stateful = self.shared.version.is_stateful();
        let sid = if is_stateful {
            self.shared.session.lock().clone()
        } else {
            None
        };
        if let Some(sid) = sid {
            // Authenticated too: on a server that requires a bearer or DPoP
            // token, an unauthenticated DELETE is a 401 and the session leaks.
            // Retry once if the server responds with a fresh `DPoP-Nonce`.
            for attempt in 0..2u8 {
                let mut req = self
                    .shared
                    .http
                    .delete(&self.shared.url)
                    .header(headers::SESSION_ID, sid.as_str())
                    .timeout(Duration::from_secs(5));
                if let Some(version) = &version {
                    req = req.header(headers::PROTOCOL_VERSION, version.as_ref());
                }
                let auth = match &self.shared.bearer {
                    Some(source) => source.authorize_request("DELETE", &self.shared.url).await,
                    None => None,
                };
                if let Some(auth) = &auth {
                    match apply_request_auth(req, auth) {
                        Ok(authed) => req = authed,
                        Err(_) => break,
                    }
                }
                let Ok(resp) = req.send().await else {
                    break;
                };
                let status = resp.status();
                let resp_nonce = dpop_nonce(resp.headers());
                if status.is_success() {
                    if let (Some(source), Some(nonce)) =
                        (&self.shared.bearer, resp_nonce.as_deref())
                    {
                        source.on_dpop_nonce(&self.shared.url, nonce).await;
                    }
                    break;
                }
                if attempt == 0
                    && status.as_u16() == 401
                    && let Some(source) = &self.shared.bearer
                {
                    let challenge = www_authenticate(resp.headers());
                    if matches!(
                        source
                            .on_http_challenge(
                                status.as_u16(),
                                challenge.as_deref(),
                                resp_nonce.as_deref(),
                                &self.shared.url,
                                auth.as_ref().map(|a| a.token.as_str()),
                            )
                            .await,
                        Ok(true)
                    ) {
                        continue;
                    }
                }
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn post_limit_matches_the_effective_capacity() {
        for (max_posts, expected) in [
            (0, 1),
            (7, 7),
            (usize::MAX, tokio::sync::Semaphore::MAX_PERMITS),
        ] {
            let transport = HttpClientTransport::new("http://localhost/mcp")
                .unwrap()
                .with_limits(HttpClientLimits {
                    max_posts,
                    ..Default::default()
                });
            assert_eq!(transport.shared.limits.max_posts, expected);
            assert_eq!(transport.shared.permits.available_permits(), expected);
        }
    }

    /// Serve `app` on an ephemeral loopback port.
    #[cfg(feature = "http-server")]
    async fn serve(app: axum::Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        addr
    }

    /// A `307`/`308` to the same origin is followed with the request's
    /// method and body, as a server behind a slash redirect needs; one to
    /// another origin, and one that would turn the `POST` into a `GET`, are
    /// not, so a bearer token stays on its origin.
    #[cfg(feature = "http-server")]
    #[tokio::test]
    async fn only_a_same_origin_307_or_308_is_followed() {
        use axum::http::{StatusCode, header};
        use axum::routing::post;

        let elsewhere = serve(axum::Router::new().route("/", post(|| async { "elsewhere" }))).await;
        let to = |status: StatusCode, location: String| {
            move || async move { (status, [(header::LOCATION, location)]) }
        };
        let app = axum::Router::new()
            .route("/mcp/", post(|body: String| async move { body }))
            .route(
                "/307",
                post(to(StatusCode::TEMPORARY_REDIRECT, "/mcp/".into())),
            )
            .route(
                "/308",
                post(to(StatusCode::PERMANENT_REDIRECT, "/mcp/".into())),
            )
            .route("/302", post(to(StatusCode::FOUND, "/mcp/".into())))
            .route(
                "/away",
                post(to(
                    StatusCode::TEMPORARY_REDIRECT,
                    format!("http://{elsewhere}/"),
                )),
            )
            .route(
                "/loop",
                post(to(StatusCode::TEMPORARY_REDIRECT, "/loop".into())),
            );
        let addr = serve(app).await;
        let client = default_http_client(reqwest::header::HeaderMap::new()).unwrap();
        let send = |path: &str| {
            client
                .post(format!("http://{addr}{path}"))
                .body("the body")
                .send()
        };

        for path in ["/307", "/308"] {
            let resp = send(path).await.unwrap();
            assert_eq!(resp.status(), 200, "{path}");
            assert_eq!(resp.text().await.unwrap(), "the body", "{path}");
        }
        assert_eq!(send("/302").await.unwrap().status(), 302);
        assert_eq!(send("/away").await.unwrap().status(), 307);
        assert_eq!(send("/loop").await.unwrap().status(), 307);
    }

    /// A bearer token goes over cleartext only to this machine.
    #[test]
    fn cleartext_bearer_is_refused_off_this_machine() {
        assert_eq!(
            cleartext_remote("http://mcp.example.com/mcp").as_deref(),
            Some("mcp.example.com")
        );
        assert_eq!(
            cleartext_remote("http://10.0.0.5:8080/mcp").as_deref(),
            Some("10.0.0.5")
        );
        for local in [
            "http://localhost:3000/mcp",
            "http://api.localhost/mcp",
            "http://127.0.0.1/mcp",
            "http://[::1]:8080/mcp",
            "https://mcp.example.com/mcp",
        ] {
            assert_eq!(cleartext_remote(local), None, "{local}");
        }
    }
    use serde_json::json;
    use turbomcp_core::JsonRpcRequest;

    #[test]
    fn the_stated_version_is_used_and_remembered() {
        let shared = Shared {
            http: reqwest::Client::new(),
            limits: HttpClientLimits::default(),
            url: "http://unused/mcp".into(),
            #[cfg(unix)]
            unix_socket: None,
            session: Mutex::new(None),
            handshake: Mutex::new(None),
            recovery: tokio::sync::Mutex::new(()),
            replay: Mutex::default(),
            version: VersionSlot::new(),
            inbound_tx: mpsc::channel(1).0,
            asked: Mutex::new(HashMap::new()),
            listening: AtomicBool::new(false),
            bearer: None,
            cleartext_bearer: false,
            header_credential: false,
            posts: Mutex::new(HashMap::new()),
            stream_ready: watch::channel(false).0,
            session_changed: watch::channel(0).0,
            failures: FailureMap::default(),
            shutdown: CancellationToken::new(),
            tasks: tokio_util::task::TaskTracker::new(),
            permits: Arc::new(tokio::sync::Semaphore::new(1024)),
        };

        // A legacy request states its revision as a transport fact.
        let msg = JsonRpcMessage::Request(JsonRpcRequest::new(1, "tools/list", None));
        assert_eq!(
            resolve_protocol_version(&msg, Some(ProtocolVersion::V2025_11_25), &shared).as_deref(),
            Some("2025-11-25")
        );

        // A draft request carries it in the body's `_meta`.
        let draft = JsonRpcMessage::Request(JsonRpcRequest::new(
            2,
            "tools/list",
            Some(json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } })),
        ));
        assert_eq!(
            resolve_protocol_version(&draft, None, &shared).as_deref(),
            Some("2026-07-28")
        );

        // A follow-up that states nothing (a response to a server request)
        // falls back to the remembered version.
        let response = JsonRpcMessage::Response(JsonRpcResponse::success(
            turbomcp_core::RequestId::from(3),
            json!({}),
        ));
        assert_eq!(
            resolve_protocol_version(&response, None, &shared).as_deref(),
            Some("2026-07-28")
        );
    }

    /// Both JSON-RPC id forms round-trip, since which one a cancellation names
    /// decides whether the right POST is dropped.
    #[test]
    fn a_cancellation_names_its_request_in_either_id_form() {
        assert_eq!(
            cancelled_request_id(Some(&json!({ "requestId": 7 }))),
            Some(RequestId::from(7))
        );
        assert_eq!(
            cancelled_request_id(Some(&json!({ "requestId": "abc" }))),
            Some(RequestId::from("abc"))
        );
    }

    /// A malformed cancellation must cancel nothing rather than guess.
    #[test]
    fn a_malformed_cancellation_names_nothing() {
        assert_eq!(cancelled_request_id(None), None);
        assert_eq!(cancelled_request_id(Some(&json!({}))), None);
        assert_eq!(
            cancelled_request_id(Some(&json!({ "requestId": { "not": "an id" } }))),
            None
        );
    }

    #[test]
    fn version_slot_failure_map_and_replay_guard_hot_paths() {
        let slot = VersionSlot::new();
        assert_eq!(slot.get(), None);
        assert!(slot.is_draft_or_unset());
        assert!(!slot.is_stateful());

        assert!(matches!(
            slot.set_str("2025-11-25"),
            Cow::Borrowed("2025-11-25")
        ));
        assert!(slot.is_stateful());
        assert!(!slot.is_draft_or_unset());
        assert!(matches!(slot.get(), Some(Cow::Borrowed("2025-11-25"))));

        assert!(matches!(
            slot.set_str("2026-07-28"),
            Cow::Borrowed("2026-07-28")
        ));
        assert!(!slot.is_stateful());
        assert!(slot.is_draft_or_unset());

        assert!(matches!(
            slot.set_str("2099-01-01"),
            Cow::Owned(ref s) if s == "2099-01-01"
        ));
        assert_eq!(slot.get().as_deref(), Some("2099-01-01"));
        slot.clear();
        assert_eq!(slot.get(), None);

        let failures = FailureMap::default();
        assert!(failures.remove(&RequestId::from(1)).is_none());
        failures.insert(RequestId::from(1), TransportFailure::StreamLost);
        assert!(failures.remove(&RequestId::from(2)).is_none());
        assert!(matches!(
            failures.remove(&RequestId::from(1)),
            Some(TransportFailure::StreamLost)
        ));
        assert!(failures.remove(&RequestId::from(1)).is_none());

        assert!(is_replayable_method(request::LOGGING_SET_LEVEL));
        assert!(is_replayable_method(request::RESOURCES_SUBSCRIBE));
        assert!(is_replayable_method(request::RESOURCES_UNSUBSCRIBE));
        assert!(!is_replayable_method("tools/call"));
        assert!(!is_replayable_method("tools/list"));
    }

    #[test]
    fn error_snippet_sanitizes_control_chars_and_bounds_length() {
        assert_eq!(pump::sanitize_error_snippet(b"   \r\n  "), None);
        let dirty = b"bad request\r\n\x1b[31mforged\x00line";
        let sanitized = pump::sanitize_error_snippet(dirty).unwrap();
        assert!(!sanitized.contains('\n') && !sanitized.contains('\r'));
        assert!(!sanitized.contains('\x1b') && !sanitized.contains('\0'));
        assert!(sanitized.contains("bad request"));

        let huge = vec![b'a'; 2048];
        let capped = pump::sanitize_error_snippet(&huge).unwrap();
        assert_eq!(capped.len(), 512);
    }
}
