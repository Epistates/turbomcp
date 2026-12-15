//! Unified error type for TurboMCP v4.
//!
//! [`McpError`] is the single user-facing error type across the SDK
//! (`McpResult<T> = Result<T, McpError>`). It carries the canonical
//! `McpError → JSON-RPC code → HTTP status` mapping in one
//! place so handler authors never re-invent error policy.
//!
//! `no_std`: errors impl [`core::error::Error`] (stable since Rust 1.81), so no
//! `thiserror` dependency is needed and the type works on `wasm32`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// The JSON-RPC error codes: JSON-RPC 2.0's own, and the ones the MCP spec
/// allocates by name.
///
/// One definition each: these numbers appear on the wire from the dispatcher,
/// the HTTP transport, and [`McpError::jsonrpc_code`], and they have already
/// been reallocated once (the `2026-07-28` RC used `-32003`/`-32004`; the
/// frozen spec moved the block to `-3202x`). Naming them keeps the next
/// reallocation a one-line change instead of a grep.
///
/// Three groups: JSON-RPC 2.0's own; the ones the MCP spec allocates from
/// `-32020` up (the `2026-07-28` three, plus two from earlier revisions that
/// stay reserved and are never reused); and this SDK's own, on the
/// `-32000..-32019` floor the spec leaves to implementations, where a
/// receiver must not read cross-implementation meaning into them.
///
/// `just test` refuses a numeric code literal outside this module.
pub mod codes {
    /// JSON-RPC 2.0: the bytes were not valid JSON.
    pub const PARSE_ERROR: i32 = -32700;
    /// JSON-RPC 2.0: valid JSON, but not a valid request object.
    pub const INVALID_REQUEST: i32 = -32600;
    /// JSON-RPC 2.0: the method does not exist or is not available.
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// JSON-RPC 2.0: invalid method parameters.
    pub const INVALID_PARAMS: i32 = -32602;
    /// JSON-RPC 2.0: internal error.
    pub const INTERNAL_ERROR: i32 = -32603;

    /// An HTTP header disagreed with the request body, or a required header is
    /// missing or malformed (transports spec §Server Validation). HTTP 400.
    pub const HEADER_MISMATCH: i32 = -32020;
    /// The request needs a client capability that was never advertised
    /// (SEP-2322 / SEP-2663). HTTP 400.
    pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i32 = -32021;
    /// The requested protocol version is not supported; `data` carries
    /// `{ supported, requested }`. HTTP 400.
    pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;
    /// A referenced entity does not exist. General-purpose, allocated by the
    /// Events extension (SEP-3415) and reusable by any extension; `data.kind`
    /// disambiguates what was missing.
    pub const NOT_FOUND: i32 = -32023;
    /// The authenticated principal is not permitted. General-purpose
    /// (SEP-3415); HTTP 403.
    pub const FORBIDDEN: i32 = -32024;
    /// A server-imposed limit or quota was reached. General-purpose
    /// (SEP-3415); `data.limit` names it and `data.max` may give its ceiling.
    pub const RESOURCE_EXHAUSTED: i32 = -32025;
    /// A well-formed request asked for a capability or option that is not
    /// supported here. General-purpose (SEP-3415); `data` identifies it.
    pub const UNSUPPORTED: i32 = -32026;
    /// A client-supplied callback endpoint failed verification or could not
    /// be reached. General-purpose (SEP-3415); `data.reason` is a fixed
    /// delivery-failure category.
    pub const CALLBACK_ENDPOINT_ERROR: i32 = -32027;

    /// Resource not found, as `2025-11-25` and earlier spell it (`data`
    /// carries `{ uri }`). `2026-07-28` answers `-32602` instead and keeps
    /// this number reserved.
    pub const LEGACY_RESOURCE_NOT_FOUND: i32 = -32002;
    /// The server needs the user to visit a URL first (`2025-11-25` only;
    /// `data` carries `{ elicitations }`). Later revisions elicit in-band.
    pub const URL_ELICITATION_REQUIRED: i32 = -32042;

    /// The implementation-defined floor: authentication, authorization,
    /// timeouts, transport failures, rate limiting, and anything else with no
    /// allocated number. The HTTP status, where there is one, is the signal.
    ///
    /// On `2026-07-28` this and [`TASK_CANCELLED`] are in the legacy
    /// `-32000..-32019` range, which "receivers MUST NOT assume any specific
    /// meaning for". They carry none there; the spec names no replacements
    /// yet, and TurboMCP will adopt its codes when it does.
    pub const SERVER_ERROR: i32 = -32000;
    /// A task was cancelled before it finished; the outcome its result
    /// request reports. Legacy-range on `2026-07-28` (see [`SERVER_ERROR`]).
    pub const TASK_CANCELLED: i32 = -32010;

    /// A stateful (`2025-11-25`, `2025-06-18`) request arrived with no live
    /// session: none was ever opened, or the one it named is gone. HTTP 400 /
    /// 404 depending on which.
    ///
    /// **Not** `-32002`, which those same revisions allocate to
    /// resource-not-found — sharing the number made a dead session and a
    /// missing resource indistinguishable to any client that maps codes. This
    /// condition has no allocated number, so it sits on the implementation-
    /// defined floor, where the HTTP status is the load-bearing signal anyway
    /// (the spec's session rules are written in terms of `404`).
    pub const NO_ACTIVE_SESSION: i32 = -32000;
}

/// The result type returned by TurboMCP handlers and most fallible APIs.
pub type McpResult<T> = Result<T, McpError>;

/// What an [`McpError`] is, with the identifiers a caller branches on.
///
/// Simple failures keep their detail in [`McpError::message`]. Structured
/// failures keep the values that are semantically part of the error — a tool
/// name, a resource URI, the scopes a step-up needs — so no caller has to
/// parse a message. [`McpError::jsonrpc_code`] maps a kind to the one code
/// its revision expects, and [`McpError::data`] derives the wire `data`
/// member from it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum McpErrorKind {
    /// Unexpected internal failure. JSON-RPC `-32603`, HTTP 500.
    Internal,
    /// Malformed or invalid request parameters at the protocol level.
    /// JSON-RPC `-32602`, HTTP 400.
    InvalidParams,
    /// The requested method is not implemented. JSON-RPC `-32601`, HTTP 404.
    MethodNotFound,
    /// The named tool does not exist. JSON-RPC `-32602`, HTTP 404: every
    /// revision lists an unknown tool under Invalid Params. (`-32601` would
    /// tell the client the server has no `tools/call` at all.)
    ToolNotFound(String),
    /// A tool ran but failed. **Not a protocol error**: returned from any
    /// `tools/call` handler, `#[tool]` or hand-written, it reaches the client
    /// as `CallToolResult { isError: true }` with the message, so the model
    /// can read it and correct course.
    ToolExecutionFailed {
        /// Tool name.
        tool: String,
    },
    /// The requested resource URI was not found. JSON-RPC `-32602`
    /// (Invalid Params — the 2026-07-28 RC moved it off `-32002`), HTTP 404.
    ResourceNotFound(String),
    /// Authentication failed or is required. JSON-RPC `-32000`, HTTP 401.
    Authentication,
    /// The identity is authenticated but not permitted. JSON-RPC `-32000`,
    /// HTTP 403.
    PermissionDenied,
    /// The identity lacks scopes the operation needs: every one it needs, not
    /// only the missing ones, so a client can ask for them in one step-up
    /// ("servers SHOULD include all scopes required for the current
    /// operation in a single challenge"). JSON-RPC `-32000` with
    /// `data: { requiredScopes }`, HTTP 403.
    ///
    /// From a `tools/call` handler it reaches the client as a tool error, as
    /// any failure does, and over HTTP with an authenticator the response is
    /// the spec's `403` with `WWW-Authenticate: Bearer
    /// error="insufficient_scope", scope="…"` instead, which an OAuth client
    /// answers by stepping up and retrying. `#[tool(scopes(…))]` raises it.
    InsufficientScope(Vec<String>),
    /// The operation timed out. JSON-RPC `-32000`, HTTP 504. Retryable.
    Timeout,
    /// Transport-level failure (connection closed, I/O error). JSON-RPC
    /// `-32000`, HTTP 503. Retryable.
    Transport,
    /// The server can't do this as it's set up now: a feature that isn't
    /// compiled in or configured, or state the operation needs that isn't
    /// there yet. JSON-RPC `-32000`, HTTP 503. Not retryable: the same call
    /// fails the same way until the server's setup changes.
    Unavailable,
    /// The requested protocol version is not supported. JSON-RPC `-32022`,
    /// HTTP 400, with the `data` `UnsupportedProtocolVersionError` requires:
    /// what was asked for and what is served.
    UnsupportedProtocolVersion {
        /// The version the client asked for, if it named one.
        requested: Option<String>,
        /// The versions this server serves.
        supported: Vec<String>,
    },
    /// Not a valid request object at all (a wrong `jsonrpc` version, or a
    /// request the connection cannot carry). JSON-RPC `-32600`, HTTP 400.
    InvalidRequest,
    /// Any other JSON-RPC error, sent as given: a code of your own on the
    /// `-32000..-32019` floor the spec leaves to implementations, an error
    /// with a `data` payload no kind models, or an error forwarded from
    /// another server ([`McpError::from_jsonrpc`]). HTTP status follows the
    /// code. The one exception is a code `2026-07-28` forbids, which that
    /// revision gets as its nearest allowed code (see
    /// [`McpError::jsonrpc_code`]).
    ///
    /// Returned from a `#[tool]`, this is a protocol error (a JSON-RPC
    /// error response), not a tool error the model reads: the explicit way to
    /// say the call could not be made, as `-32042` URL elicitation requires.
    ///
    /// Prefer a named kind where one fits: those render the code each
    /// revision expects.
    Rpc {
        /// The JSON-RPC error code.
        code: i32,
    },
    /// The request requires a client capability that was not advertised.
    /// JSON-RPC `-32021`, HTTP 400.
    MissingRequiredCapability(String),
    /// An HTTP header did not match the corresponding request-body value
    /// (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, `Mcp-Param-*`).
    /// JSON-RPC `-32020`, HTTP 400.
    HeaderMismatch,
    /// MRTR abort sentinel (SEP-2322): a handler asked the client for input
    /// (`ctx.client.elicit(…)`) that the request didn't carry yet. It exists
    /// so the abort can ride `?` through user code; the dispatcher intercepts
    /// it and answers an `InputRequiredResult` — it is never a user-visible
    /// error. The codes below are defensive fallbacks only.
    #[doc(hidden)]
    InputRequired,
}

impl McpErrorKind {
    /// The kind's stable `snake_case` name: `invalid_params`,
    /// `resource_not_found`, `tool_execution_failed`, and so on, one per
    /// variant, never renamed.
    ///
    /// This is what a tool error result carries under
    /// [`ERROR_KIND`](crate::meta::keys::ERROR_KIND) in its `_meta`, so a
    /// client can branch on the failure without parsing its text, and it
    /// suits log fields and metric labels for the same reason.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::InvalidParams => "invalid_params",
            Self::MethodNotFound => "method_not_found",
            Self::ToolNotFound(_) => "tool_not_found",
            Self::ToolExecutionFailed { .. } => "tool_execution_failed",
            Self::ResourceNotFound(_) => "resource_not_found",
            Self::Authentication => "authentication",
            Self::PermissionDenied => "permission_denied",
            Self::InsufficientScope(_) => "insufficient_scope",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Unavailable => "unavailable",
            Self::UnsupportedProtocolVersion { .. } => "unsupported_protocol_version",
            Self::InvalidRequest => "invalid_request",
            Self::Rpc { .. } => "rpc",
            Self::MissingRequiredCapability(_) => "missing_required_capability",
            Self::HeaderMismatch => "header_mismatch",
            Self::InputRequired => "input_required",
        }
    }
}

/// The unified error type for TurboMCP v4.
///
/// An error is a [`kind`](Self::kind), a human [`message`](Self::message),
/// optional JSON-RPC [`data`](Self::data), and an optional [`source`] cause.
/// Every error the SDK sends goes through
/// [`jsonrpc_code`](Self::jsonrpc_code), which maps the kind to the code its
/// revision expects. [`http_status`](Self::http_status) is a separate
/// suggestion for an HTTP layer of your own; the Streamable HTTP transport
/// answers errors in a JSON-RPC body and sets its few non-`200` statuses from
/// the spec's rules.
///
/// [`source`]: core::error::Error::source
#[derive(Clone)]
pub struct McpError {
    kind: McpErrorKind,
    message: String,
    // Boxed to keep `McpError` (and therefore every `Result<_, McpError>`)
    // small; most errors carry no data at all.
    data: Option<alloc::boxed::Box<serde_json::Value>>,
    source: Option<alloc::sync::Arc<dyn core::error::Error + Send + Sync + 'static>>,
}

impl McpError {
    /// What kind of failure this is.
    #[must_use]
    pub const fn kind(&self) -> &McpErrorKind {
        &self.kind
    }

    /// The human-readable detail. For a structured kind this is the text
    /// beside the identifier (the tool name, URI or scopes); for
    /// [`McpErrorKind::Rpc`] it is the message the peer sent.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The `data` attached with [`with_data`](Self::with_data), if any.
    ///
    /// This is the caller's own payload. [`to_jsonrpc_error`](Self::to_jsonrpc_error)
    /// merges the spec-mandated members derived from the kind over it.
    #[must_use]
    pub const fn data(&self) -> Option<&serde_json::Value> {
        match &self.data {
            Some(data) => Some(&**data),
            None => None,
        }
    }

    /// Attach a cause. The error keeps its kind, message and data; the cause
    /// is available through [`core::error::Error::source`] and operator logs.
    #[must_use]
    pub fn with_source(mut self, source: impl core::error::Error + Send + Sync + 'static) -> Self {
        self.source = Some(alloc::sync::Arc::new(source));
        self
    }

    /// Replace the human-readable [`message`](Self::message), keeping the
    /// kind and everything it identifies.
    ///
    /// A structured kind's constructor uses its identifier as the message:
    /// [`resource_not_found(uri)`](Self::resource_not_found) says only the
    /// URI. This says what went wrong in words instead, without giving up the
    /// kind a client branches on or the `data` the spec requires of it:
    ///
    /// ```
    /// # use turbomcp_core::{McpError, McpErrorKind};
    /// let e = McpError::resource_not_found("vault://main/notes/todo.md")
    ///     .with_message("no note `notes/todo.md` in vault `main`");
    /// assert_eq!(e.kind(), &McpErrorKind::ResourceNotFound("vault://main/notes/todo.md".into()));
    /// assert_eq!(e.to_string(), "resource not found: no note `notes/todo.md` in vault `main`");
    /// ```
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }
}

impl fmt::Debug for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpError")
            .field("kind", &self.kind)
            .field("message", &self.message)
            .field("data", &self.data)
            .field(
                "source",
                &self.source.as_ref().map(alloc::string::ToString::to_string),
            )
            .finish()
    }
}

impl PartialEq for McpError {
    fn eq(&self, other: &Self) -> bool {
        // The cause is diagnostic context, not part of the error's identity:
        // two failures with the same kind, message and data are the same
        // error on the wire.
        self.kind == other.kind && self.message == other.message && self.data == other.data
    }
}

impl Eq for McpError {}

impl McpError {
    fn new(kind: McpErrorKind, message: String) -> Self {
        Self {
            kind,
            message,
            data: None,
            source: None,
        }
    }

    /// Construct an internal error.
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Internal, msg.into())
    }
    /// Construct an invalid-params error.
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::InvalidParams, msg.into())
    }
    /// Construct a method-not-found error.
    pub fn method_not_found(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::MethodNotFound, msg.into())
    }
    /// Construct a tool-not-found error.
    pub fn tool_not_found(name: impl Into<String>) -> Self {
        let name = name.into();
        Self::new(McpErrorKind::ToolNotFound(name.clone()), name)
    }
    /// Construct a tool-execution-failed error.
    pub fn tool_execution_failed(tool: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::new(
            McpErrorKind::ToolExecutionFailed { tool: tool.into() },
            reason.into(),
        )
    }
    /// Construct a resource-not-found error.
    pub fn resource_not_found(uri: impl Into<String>) -> Self {
        let uri = uri.into();
        Self::new(McpErrorKind::ResourceNotFound(uri.clone()), uri)
    }
    /// Construct an authentication error.
    pub fn authentication(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Authentication, msg.into())
    }
    /// Construct a permission-denied error.
    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::PermissionDenied, msg.into())
    }
    /// Construct an [`McpErrorKind::InsufficientScope`]: the operation needs
    /// `scopes`.
    pub fn insufficient_scope<I, S>(scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let scopes: Vec<String> = scopes.into_iter().map(Into::into).collect();
        let message = scopes.join(", ");
        Self::new(McpErrorKind::InsufficientScope(scopes), message)
    }
    /// Construct a timeout error.
    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Timeout, msg.into())
    }
    /// Construct an error for an operation the server can't do as it's set
    /// up now ([`McpErrorKind::Unavailable`]).
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Unavailable, msg.into())
    }
    /// Construct a transport error.
    pub fn transport(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Transport, msg.into())
    }
    /// Construct an invalid-request error.
    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::InvalidRequest, msg.into())
    }
    /// Construct a missing-required-capability error.
    #[must_use]
    pub fn missing_required_capability(capability: impl Into<String>) -> Self {
        let capability = capability.into();
        Self::new(
            McpErrorKind::MissingRequiredCapability(capability.clone()),
            capability,
        )
    }
    /// Construct a header-mismatch error.
    #[must_use]
    pub fn header_mismatch(msg: impl Into<String>) -> Self {
        Self::new(McpErrorKind::HeaderMismatch, msg.into())
    }
    /// Construct an unsupported-protocol-version error.
    #[must_use]
    pub fn unsupported_protocol_version(
        requested: Option<impl Into<String>>,
        supported: Vec<String>,
    ) -> Self {
        let requested = requested.map(Into::into);
        let message = requested.clone().unwrap_or_default();
        Self::new(
            McpErrorKind::UnsupportedProtocolVersion {
                requested,
                supported,
            },
            message,
        )
    }
    /// Construct an [`McpErrorKind::Rpc`] with no `data`; add it with
    /// [`with_data`](Self::with_data).
    pub fn rpc(code: i32, message: impl Into<String>) -> Self {
        Self::new(McpErrorKind::Rpc { code }, message.into())
    }

    /// The internal MRTR suspension sentinel. Dispatchers intercept it; a
    /// caller that sees one unintercepted is looking at a bug.
    #[doc(hidden)]
    #[must_use]
    pub fn input_required() -> Self {
        Self::new(McpErrorKind::InputRequired, String::new())
    }

    /// Whether this error is the internal MRTR suspension sentinel.
    #[must_use]
    pub fn is_input_required(&self) -> bool {
        matches!(self.kind, McpErrorKind::InputRequired)
    }

    /// The raw internal error detail, if this is an internal error.
    ///
    /// [`to_jsonrpc_error`](Self::to_jsonrpc_error) redacts internal details
    /// to `"Internal error"` on the wire; inspect this method (or `Display`)
    /// for operator logs.
    #[must_use]
    pub fn internal_detail(&self) -> Option<&str> {
        match self.kind {
            McpErrorKind::Internal => Some(&self.message),
            _ => None,
        }
    }

    /// Attach `data`, the JSON-RPC error's `data` member.
    ///
    /// Where the spec defines `data` for the kind (`requiredScopes`,
    /// `requiredCapabilities`, `supported`, `uri`), an object's members are
    /// added beside the spec's, which win on a clash, and data that isn't an
    /// object is not sent. Attaching data again replaces it. The MRTR
    /// input-required sentinel takes no data.
    #[must_use]
    pub fn with_data(mut self, value: serde_json::Value) -> Self {
        if matches!(self.kind, McpErrorKind::InputRequired) {
            return self;
        }
        self.data = Some(alloc::boxed::Box::new(value));
        self
    }

    /// `URLElicitationRequiredError` (`-32042`, `2025-11-25`): the request
    /// can't go ahead until the user completes the URL-mode `elicitations`
    /// (each an `ElicitRequestURLParams` object, with its `elicitationId`).
    /// A protocol error, so a `#[tool]` returning it is answered with it, not
    /// with a tool error. `2026-07-28` removed the code (it asks for input
    /// with `InputRequiredResult` instead), and gets `-32603`.
    #[must_use]
    pub fn url_elicitation_required(
        message: impl Into<String>,
        elicitations: alloc::vec::Vec<serde_json::Value>,
    ) -> Self {
        Self::rpc(codes::URL_ELICITATION_REQUIRED, message)
            .with_data(serde_json::json!({ "elicitations": elicitations }))
    }

    /// The error a peer sent, as an `McpError`: the reverse of
    /// [`to_jsonrpc_error`](Self::to_jsonrpc_error) for `version`, the
    /// revision that peer speaks.
    ///
    /// The codes that differ between revisions come back as their named
    /// kinds, so a gateway relaying a `2026-07-28` server's
    /// resource-not-found to a `2025-11-25` client sends `-32002`, not the
    /// `-32602` it received. Everything else comes back as
    /// [`McpErrorKind::Rpc`], exactly as sent, so relaying it changes nothing.
    #[must_use]
    pub fn from_jsonrpc(error: &crate::JsonRpcError, version: &crate::ProtocolVersion) -> Self {
        if let Some(named) = Self::named_from_jsonrpc(error, version) {
            return named;
        }
        let mut decoded = Self::rpc(error.code, error.message.clone());
        if let Some(data) = &error.data {
            decoded = decoded.with_data(data.clone());
        }
        decoded
    }

    /// The named variant a version-split or structured wire error stands for,
    /// read from its `data`. `None` when the payload doesn't say enough to
    /// rebuild it faithfully.
    fn named_from_jsonrpc(
        error: &crate::JsonRpcError,
        version: &crate::ProtocolVersion,
    ) -> Option<Self> {
        let data = error.data.as_ref()?;
        let not_found = Self::resource_not_found("").jsonrpc_code(version);
        match error.code {
            // Two revisions, two numbers; on `2026-07-28` where the code is
            // shared with Invalid Params, require `data` to be solely
            // `{"uri": "..."}` so param-validation errors that happen to carry
            // a `"uri"` field alongside other diagnostics are not reclassified.
            code if code == not_found => {
                let obj = data.as_object()?;
                if code == codes::INVALID_PARAMS && obj.len() != 1 {
                    return None;
                }
                let uri = obj.get("uri")?.as_str()?;
                let named = Self::resource_not_found(uri);
                // A message this SDK rendered with its own wording carries
                // whatever `with_message` said; keep it across the relay. Any
                // other peer's wording stays theirs to have chosen.
                Some(match error.message.strip_prefix("resource not found: ") {
                    Some(message) if message != uri => named.with_message(message),
                    _ => named,
                })
            }
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY => {
                capability_path(data.get("requiredCapabilities")?)
                    .map(Self::missing_required_capability)
            }
            codes::UNSUPPORTED_PROTOCOL_VERSION => {
                let supported = data
                    .get("supported")?
                    .as_array()?
                    .iter()
                    .map(|v| v.as_str().map(String::from))
                    .collect::<Option<Vec<_>>>()?;
                let requested = data
                    .get("requested")
                    .and_then(serde_json::Value::as_str)
                    .filter(|r| !r.is_empty())
                    .map(String::from);
                Some(Self::unsupported_protocol_version(requested, supported))
            }
            codes::SERVER_ERROR => data
                .get("requiredScopes")?
                .as_array()?
                .iter()
                .map(|v| v.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
                .map(Self::insufficient_scope),
            _ => None,
        }
    }

    /// The JSON-RPC error code for this error **as `version` spells it**.
    ///
    /// There is no version-less form: two codes differ by revision, and a
    /// default would be right for one and wrong for the other.
    ///
    /// - Resource not found is `-32002` through `2025-11-25` and `-32602`
    ///   (Invalid Params) from `2026-07-28`, which renumbered it to align with
    ///   JSON-RPC.
    /// - A missing client capability is `-32021` only from `2026-07-28`, which
    ///   allocated it. No older schema defines that code, and on the stateful
    ///   revisions capabilities are fixed at `initialize`, so its "re-declare
    ///   and retry" affordance cannot be used either: there it is `-32602`.
    ///
    /// [`McpErrorKind::ToolExecutionFailed`] has no protocol-level code: a tool
    /// failure is a `CallToolResult { isError: true }`. It answers `-32603`
    /// only as a fallback.
    #[must_use]
    pub fn jsonrpc_code(&self, version: &crate::ProtocolVersion) -> i32 {
        // The revisions before `2026-07-28` renumbered. An unknown version
        // gets the current codes.
        let earlier = version.is_stateful();
        match &self.kind {
            McpErrorKind::Internal
            | McpErrorKind::ToolExecutionFailed { .. }
            | McpErrorKind::InputRequired => codes::INTERNAL_ERROR,
            McpErrorKind::ResourceNotFound(_) if earlier => codes::LEGACY_RESOURCE_NOT_FOUND,
            McpErrorKind::MissingRequiredCapability(_) | McpErrorKind::HeaderMismatch
                if earlier =>
            {
                codes::INVALID_PARAMS
            }
            McpErrorKind::UnsupportedProtocolVersion { .. } if earlier => codes::INVALID_REQUEST,
            McpErrorKind::InvalidParams
            | McpErrorKind::ResourceNotFound(_)
            | McpErrorKind::ToolNotFound(_) => codes::INVALID_PARAMS,
            McpErrorKind::MethodNotFound => codes::METHOD_NOT_FOUND,
            McpErrorKind::Authentication
            | McpErrorKind::PermissionDenied
            | McpErrorKind::InsufficientScope(_)
            | McpErrorKind::Timeout
            | McpErrorKind::Transport
            | McpErrorKind::Unavailable => codes::SERVER_ERROR,
            McpErrorKind::HeaderMismatch => codes::HEADER_MISMATCH,
            McpErrorKind::MissingRequiredCapability(_) => codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            McpErrorKind::UnsupportedProtocolVersion { .. } => codes::UNSUPPORTED_PROTOCOL_VERSION,
            McpErrorKind::InvalidRequest => codes::INVALID_REQUEST,
            // A code sent as given, except where `2026-07-28` forbids it: a
            // relayed legacy resource-not-found becomes that revision's
            // spelling, and the rest of what it says "MUST NOT" be emitted
            // (`-32042`, and anything in `-32020..-32099` it did not define)
            // is an internal error rather than a code a peer can't read.
            McpErrorKind::Rpc { code } if !earlier => match *code {
                codes::LEGACY_RESOURCE_NOT_FOUND => codes::INVALID_PARAMS,
                codes::URL_ELICITATION_REQUIRED => codes::INTERNAL_ERROR,
                c if (-32099..=-32020).contains(&c)
                    && !matches!(
                        c,
                        codes::HEADER_MISMATCH
                            | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
                            | codes::UNSUPPORTED_PROTOCOL_VERSION
                            | codes::NOT_FOUND
                            | codes::FORBIDDEN
                            | codes::RESOURCE_EXHAUSTED
                            | codes::UNSUPPORTED
                            | codes::CALLBACK_ENDPOINT_ERROR
                    ) =>
                {
                    codes::INTERNAL_ERROR
                }
                c => c,
            },
            McpErrorKind::Rpc { code } => *code,
        }
    }

    /// This error as the JSON-RPC error object `version` expects: its code
    /// ([`jsonrpc_code`](Self::jsonrpc_code)), its message, and the `data` the
    /// spec requires for the codes that carry one.
    ///
    /// **Safe by default:** an internal error is redacted to
    /// `"Internal error"` on the wire so raw cause chains, paths, and SQL
    /// errors are never leaked unintentionally. Use
    /// [`to_jsonrpc_error_verbose`](Self::to_jsonrpc_error_verbose) for local
    /// development diagnostics.
    ///
    /// This is the redaction for code that renders an error itself, such as
    /// a layer outside the server. A server's own dispatcher renders verbose
    /// and then masks with its own text, `internal error (ref: <id>; details
    /// in the server log)`, logging the detail under that reference, unless
    /// it is built with `with_verbose_internal_errors()`.
    #[must_use]
    pub fn to_jsonrpc_error(&self, version: &crate::ProtocolVersion) -> crate::JsonRpcError {
        let message = if matches!(self.kind, McpErrorKind::Internal) {
            alloc::string::String::from("Internal error")
        } else {
            self.to_string()
        };
        crate::JsonRpcError {
            code: self.jsonrpc_code(version),
            message,
            data: self.jsonrpc_data(),
        }
    }

    /// Like [`to_jsonrpc_error`](Self::to_jsonrpc_error), but includes the full
    /// [`Display`](core::fmt::Display) text of an internal error on the wire.
    /// Intended for local development and testing, not untrusted production
    /// traffic.
    #[must_use]
    pub fn to_jsonrpc_error_verbose(
        &self,
        version: &crate::ProtocolVersion,
    ) -> crate::JsonRpcError {
        crate::JsonRpcError {
            code: self.jsonrpc_code(version),
            message: self.to_string(),
            data: self.jsonrpc_data(),
        }
    }

    /// The `data` member [`to_jsonrpc_error`](Self::to_jsonrpc_error) sends:
    /// what the spec mandates for the kind (`uri`, `requiredScopes`,
    /// `requiredCapabilities`, `supported`), with the caller's attached
    /// [`data`](Self::data) merged beside it. The spec's members win on a
    /// clash; attached data that isn't an object is not sent when the kind
    /// has a mandated object.
    #[must_use]
    pub fn jsonrpc_data(&self) -> Option<serde_json::Value> {
        use serde_json::json;
        let spec = match &self.kind {
            McpErrorKind::ResourceNotFound(uri) => Some(json!({ "uri": uri })),
            // `MissingRequiredClientCapabilityError` names what the client
            // failed to declare as a `ClientCapabilities` object it can merge
            // into its own declaration and retry. Dotted sub-capabilities
            // (`elicitation.url`) fold into nested objects, while reverse-DNS
            // extension identifiers (`extensions.io.modelcontextprotocol/ui`)
            // keep the extension id intact as a single key under `extensions`.
            McpErrorKind::MissingRequiredCapability(capability) => {
                let required = if let Some(ext) = capability.strip_prefix("extensions.")
                    && !ext.is_empty()
                {
                    json!({ "extensions": { ext: {} } })
                } else {
                    capability
                        .split('.')
                        .filter(|segment| !segment.is_empty())
                        .rev()
                        .fold(json!({}), |acc, segment| json!({ segment: acc }))
                };
                Some(json!({ "requiredCapabilities": required }))
            }
            // `data: { supported, requested }`, both required by the schema.
            McpErrorKind::UnsupportedProtocolVersion {
                requested,
                supported,
            } => Some(json!({
                "supported": supported,
                "requested": requested.as_deref().unwrap_or(""),
            })),
            McpErrorKind::InsufficientScope(scopes) => Some(json!({ "requiredScopes": scopes })),
            _ => None,
        };
        match (spec, self.data.as_deref()) {
            (Some(serde_json::Value::Object(mut spec)), Some(serde_json::Value::Object(own))) => {
                for (key, value) in own {
                    spec.entry(key.clone()).or_insert_with(|| value.clone());
                }
                Some(serde_json::Value::Object(spec))
            }
            (Some(spec), _) => Some(spec),
            (None, own) => own.cloned(),
        }
    }

    /// The HTTP status equivalent for this error.
    ///
    /// An embedder affordance: the bundled Streamable HTTP transport never
    /// calls this — a handler's `McpError` renders as a JSON-RPC error *body*
    /// over HTTP 200, per spec. Use it when surfacing `McpError` through your
    /// own HTTP layer (REST gateways, health/admin endpoints, custom
    /// authenticators).
    #[must_use]
    pub fn http_status(&self) -> u16 {
        match &self.kind {
            McpErrorKind::Internal | McpErrorKind::InputRequired => 500,
            McpErrorKind::InvalidParams
            | McpErrorKind::InvalidRequest
            | McpErrorKind::UnsupportedProtocolVersion { .. }
            | McpErrorKind::MissingRequiredCapability(_)
            | McpErrorKind::HeaderMismatch => 400,
            McpErrorKind::Rpc { code } => match *code {
                codes::METHOD_NOT_FOUND | codes::LEGACY_RESOURCE_NOT_FOUND => 404,
                codes::PARSE_ERROR
                | codes::INVALID_REQUEST
                | codes::INVALID_PARAMS
                | codes::HEADER_MISMATCH
                | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
                | codes::UNSUPPORTED_PROTOCOL_VERSION => 400,
                _ => 500,
            },
            McpErrorKind::MethodNotFound
            | McpErrorKind::ToolNotFound(_)
            | McpErrorKind::ResourceNotFound(_) => 404,
            McpErrorKind::ToolExecutionFailed { .. } => 200,
            McpErrorKind::Authentication => 401,
            McpErrorKind::PermissionDenied | McpErrorKind::InsufficientScope(_) => 403,
            McpErrorKind::Timeout => 504,
            McpErrorKind::Transport | McpErrorKind::Unavailable => 503,
        }
    }

    /// Whether a caller may reasonably retry after this error.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, McpErrorKind::Timeout | McpErrorKind::Transport)
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            McpErrorKind::Internal => write!(f, "internal error: {}", self.message),
            McpErrorKind::InvalidParams => write!(f, "invalid params: {}", self.message),
            McpErrorKind::MethodNotFound => write!(f, "method not found: {}", self.message),
            // The structured kinds default their message to the identifier,
            // so these read the same unless `with_message` said more.
            McpErrorKind::ToolNotFound(_) => write!(f, "tool not found: {}", self.message),
            McpErrorKind::ToolExecutionFailed { tool } => {
                write!(f, "tool '{tool}' failed: {}", self.message)
            }
            McpErrorKind::ResourceNotFound(_) => write!(f, "resource not found: {}", self.message),
            McpErrorKind::Authentication => write!(f, "authentication error: {}", self.message),
            McpErrorKind::PermissionDenied => write!(f, "permission denied: {}", self.message),
            McpErrorKind::InsufficientScope(scopes) => {
                let named = scopes.join(", ");
                if self.message == named {
                    write!(f, "insufficient scope: requires {named}")
                } else {
                    write!(f, "insufficient scope: {}", self.message)
                }
            }
            McpErrorKind::Timeout => write!(f, "timeout: {}", self.message),
            McpErrorKind::Transport => write!(f, "transport error: {}", self.message),
            McpErrorKind::Unavailable => write!(f, "unavailable: {}", self.message),
            McpErrorKind::UnsupportedProtocolVersion {
                requested,
                supported,
            } if self.message == requested.as_deref().unwrap_or_default() => {
                let requested = requested.as_deref().unwrap_or("none");
                write!(
                    f,
                    "unsupported protocol version {requested}; supported: {}",
                    supported.join(", ")
                )
            }
            McpErrorKind::UnsupportedProtocolVersion { .. } => {
                write!(f, "unsupported protocol version: {}", self.message)
            }
            McpErrorKind::InvalidRequest => write!(f, "invalid request: {}", self.message),
            McpErrorKind::Rpc { .. } => f.write_str(&self.message),
            McpErrorKind::MissingRequiredCapability(_) => {
                write!(f, "missing required capability: {}", self.message)
            }
            McpErrorKind::HeaderMismatch => write!(f, "header mismatch: {}", self.message),
            McpErrorKind::InputRequired => {
                write!(f, "input required (unintercepted MRTR abort)")
            }
        }
    }
}

impl core::error::Error for McpError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn core::error::Error + 'static))
    }
}
/// is `elicitation.url`). `None` for several capabilities, or a key with a dot
/// in it that a path could not spell.
fn capability_path(required: &serde_json::Value) -> Option<String> {
    let mut path = String::new();
    let mut node = required.as_object()?;
    loop {
        let mut keys = node.iter();
        let (key, child) = keys.next()?;
        let in_extensions = path == "extensions";
        if keys.next().is_some() || key.is_empty() || (!in_extensions && key.contains('.')) {
            return None;
        }
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(key);
        match child.as_object() {
            Some(next) if next.is_empty() => return Some(path),
            Some(next) if !in_extensions => node = next,
            _ => return None,
        }
    }
}

/// A JSON failure inside a handler is the server's: the macro has already
/// validated the client's arguments before the handler runs, so what fails
/// here is an upstream response, a stored document, or a value that won't
/// serialize. Answering Invalid Params blamed the client, which then never
/// retried, and quoted upstream internals at it. Map to
/// [`McpError::invalid_params`] yourself where the input really is the
/// client's.
impl From<serde_json::Error> for McpError {
    fn from(e: serde_json::Error) -> Self {
        Self::internal(e.to_string()).with_source(e)
    }
}

/// A snapshot of an error chain, for [`McpError::from_error`], which is
/// handed a borrowed error it cannot take ownership of.
#[derive(Clone, Debug)]
struct ErrorSnapshot(String);

impl fmt::Display for ErrorSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for ErrorSnapshot {}

fn error_chain_text(error: &(dyn core::error::Error + 'static)) -> String {
    use core::fmt::Write as _;
    let mut text = alloc::string::ToString::to_string(error);
    let mut cause = error.source();
    while let Some(next) = cause {
        let _ = write!(text, ": {next}");
        cause = next.source();
    }
    text
}

impl McpError {
    /// An [`McpErrorKind::Internal`] carrying `error` and every cause behind it
    /// (`outer: cause: root`), so `?` on a library error keeps the chain the
    /// operator needs. The client doesn't see the text by default: a server
    /// masks it with a reference and logs it
    /// (`ServerBuilder::with_verbose_internal_errors` sends it instead), and
    /// [`to_jsonrpc_error`](Self::to_jsonrpc_error) outside a server redacts
    /// it to `"Internal error"`.
    #[must_use]
    pub fn from_error(error: &(dyn core::error::Error + 'static)) -> Self {
        let text = error_chain_text(error);
        Self {
            kind: McpErrorKind::Internal,
            message: text.clone(),
            data: None,
            source: Some(alloc::sync::Arc::new(ErrorSnapshot(text))),
        }
    }
}

/// An I/O failure in a handler (`std::fs::read(path)?`): a timeout is
/// [`McpErrorKind::Timeout`], anything else [`McpErrorKind::Internal`] with its
/// causes.
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl From<std::io::Error> for McpError {
    fn from(e: std::io::Error) -> Self {
        let kind = match e.kind() {
            std::io::ErrorKind::TimedOut => McpErrorKind::Timeout,
            _ => McpErrorKind::Internal,
        };
        let message = error_chain_text(&e);
        Self {
            kind,
            message,
            data: None,
            source: Some(alloc::sync::Arc::new(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "std")]
    #[test]
    fn an_io_error_keeps_its_causes() {
        #[derive(Debug)]
        struct Root;
        impl core::fmt::Display for Root {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("disk on fire")
            }
        }
        impl std::error::Error for Root {}
        let io = std::io::Error::other(Root);
        assert_eq!(McpError::from(io), McpError::internal("disk on fire"));

        #[derive(Debug)]
        struct Outer(Root);
        impl core::fmt::Display for Outer {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("reading config")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        assert_eq!(
            McpError::from_error(&Outer(Root)),
            McpError::internal("reading config: disk on fire")
        );
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "slow");
        assert!(matches!(
            McpError::from(timed_out).kind(),
            McpErrorKind::Timeout
        ));
    }
    use alloc::vec;

    #[test]
    fn code_and_status_mapping() {
        assert_eq!(
            McpError::internal("x").jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32603
        );
        assert_eq!(
            McpError::invalid_params("x").jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32602
        );
        assert_eq!(
            McpError::method_not_found("x").jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32601
        );
        // The frozen `2026-07-28` allocation; the RC used -32004/-32003 and
        // had no header-mismatch code at all.
        assert_eq!(
            McpError::unsupported_protocol_version(Some("x"), Vec::new())
                .jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32022
        );
        assert_eq!(
            McpError::missing_required_capability("x")
                .jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32021
        );
        // `-32021` is a `2026-07-28` allocation; no older schema defines it.
        let missing = McpError::missing_required_capability("x");
        assert_eq!(
            missing.jsonrpc_code(&crate::ProtocolVersion::V2026_07_28),
            -32021
        );
        assert_eq!(
            missing.jsonrpc_code(&crate::ProtocolVersion::V2025_11_25),
            -32602
        );
        assert_eq!(
            missing.jsonrpc_code(&crate::ProtocolVersion::V2025_06_18),
            -32602
        );
        assert_eq!(
            McpError::header_mismatch("x").jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32020
        );
        assert_eq!(McpError::authentication("x").http_status(), 401);
        assert_eq!(McpError::permission_denied("x").http_status(), 403);
        assert_eq!(McpError::timeout("x").http_status(), 504);
        let unavailable = McpError::unavailable("no vault is open");
        assert_eq!(unavailable.http_status(), 503);
        assert!(!unavailable.is_retryable());
        assert_eq!(unavailable.kind().name(), "unavailable");
        assert_eq!(unavailable.to_string(), "unavailable: no vault is open");
        for version in crate::ProtocolVersion::SUPPORTED {
            assert_eq!(unavailable.jsonrpc_code(version), codes::SERVER_ERROR);
        }
        // Tool execution failure is a tool-level error, not protocol-level.
        assert_eq!(
            McpError::tool_execution_failed("t", "boom").http_status(),
            200
        );
    }

    #[test]
    fn resource_not_found_is_version_split() {
        use crate::ProtocolVersion as V;
        let err = McpError::resource_not_found("mem://gone");
        // The RC renumbered it to Invalid Params; earlier revisions keep the
        // MCP-specific -32002 their spec text prescribes.
        assert_eq!(
            err.jsonrpc_code(&V::Unknown("2099-01-01".into())),
            -32602,
            "an unknown version gets the current code"
        );
        assert_eq!(err.jsonrpc_code(&V::V2026_07_28), -32602);
        for legacy in [
            V::V2024_11_05,
            V::V2025_03_26,
            V::V2025_06_18,
            V::V2025_11_25,
        ] {
            assert_eq!(err.jsonrpc_code(&legacy), -32002, "{legacy:?}");
        }
        // `HeaderMismatch` and `UnsupportedProtocolVersion` step down on earlier
        // revisions that predate `-32020` / `-32022`.
        assert_eq!(
            McpError::header_mismatch("x").jsonrpc_code(&V::V2026_07_28),
            codes::HEADER_MISMATCH
        );
        assert_eq!(
            McpError::header_mismatch("x").jsonrpc_code(&V::V2025_11_25),
            codes::INVALID_PARAMS
        );
        assert_eq!(
            McpError::unsupported_protocol_version(Some("x"), vec!["2025-11-25".into()])
                .jsonrpc_code(&V::V2026_07_28),
            codes::UNSUPPORTED_PROTOCOL_VERSION
        );
        assert_eq!(
            McpError::unsupported_protocol_version(Some("x"), vec!["2025-11-25".into()])
                .jsonrpc_code(&V::V2025_11_25),
            codes::INVALID_REQUEST
        );
        // Every other variant is version-stable.
        for e in [
            McpError::internal("x"),
            McpError::invalid_params("x"),
            McpError::tool_not_found("x"),
        ] {
            assert_eq!(
                e.jsonrpc_code(&V::V2025_11_25),
                e.jsonrpc_code(&crate::ProtocolVersion::LATEST),
                "{e}"
            );
        }
        // Safe-by-default internal error redaction + extension capability path.
        let masked = McpError::internal("postgres://secret").to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(masked.message, "Internal error");
        let verbose =
            McpError::internal("postgres://secret").to_jsonrpc_error_verbose(&V::V2026_07_28);
        assert!(verbose.message.contains("postgres://secret"));
        let ext_err =
            McpError::missing_required_capability("extensions.io.modelcontextprotocol/ui")
                .to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(
            ext_err.data,
            Some(serde_json::json!({
                "requiredCapabilities": { "extensions": { "io.modelcontextprotocol/ui": {} } }
            }))
        );
        assert_eq!(
            McpError::from_jsonrpc(&ext_err, &V::V2026_07_28),
            McpError::missing_required_capability("extensions.io.modelcontextprotocol/ui")
        );
    }

    #[test]
    fn auth_group_maps_to_minus_32000() {
        // `-32000` (implementation-defined floor). The spec's own allocations
        // live up at `-3202x`, so this whole group stays clear of them.
        for e in [
            McpError::authentication("x"),
            McpError::permission_denied("x"),
            McpError::timeout("x"),
            McpError::transport("x"),
        ] {
            assert_eq!(
                e.jsonrpc_code(&crate::ProtocolVersion::LATEST),
                -32000,
                "{e}"
            );
        }
    }

    #[test]
    fn http_status_covers_every_variant() {
        // The whole table: a regression in any arm must fail here.
        assert_eq!(McpError::internal("x").http_status(), 500);
        assert_eq!(McpError::input_required().http_status(), 500);
        assert_eq!(McpError::invalid_params("x").http_status(), 400);
        assert_eq!(
            McpError::unsupported_protocol_version(Some("x"), Vec::new()).http_status(),
            400
        );
        assert_eq!(
            McpError::missing_required_capability("x").http_status(),
            400
        );
        assert_eq!(McpError::header_mismatch("x").http_status(), 400);
        assert_eq!(McpError::method_not_found("x").http_status(), 404);
        assert_eq!(McpError::tool_not_found("x").http_status(), 404);
        assert_eq!(McpError::resource_not_found("x").http_status(), 404);
        assert_eq!(McpError::authentication("x").http_status(), 401);
        assert_eq!(McpError::permission_denied("x").http_status(), 403);
        assert_eq!(McpError::timeout("x").http_status(), 504);
        assert_eq!(McpError::transport("x").http_status(), 503);
        assert_eq!(
            McpError::tool_execution_failed("t", "boom").http_status(),
            200
        );
    }

    #[test]
    fn serde_json_errors_are_the_servers() {
        let e = serde_json::from_str::<u32>("not json").unwrap_err();
        let mcp: McpError = e.into();
        assert!(matches!(mcp.kind(), McpErrorKind::Internal));
        assert_eq!(
            mcp.jsonrpc_code(&crate::ProtocolVersion::LATEST),
            codes::INTERNAL_ERROR
        );
    }

    /// A dotted sub-capability path comes back as the nesting
    /// `ClientCapabilities` actually has. `{"elicitation.url": {}}` names no
    /// field; a client that merges it and retries declares a bogus top-level
    /// key, fails the same check, and loops.
    #[test]
    fn a_dotted_capability_path_nests() {
        let v = crate::ProtocolVersion::V2026_07_28;
        let flat = McpError::missing_required_capability("sampling").to_jsonrpc_error(&v);
        assert_eq!(flat.code, codes::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(
            flat.data,
            Some(serde_json::json!({ "requiredCapabilities": { "sampling": {} } }))
        );
        let nested = McpError::missing_required_capability("elicitation.url").to_jsonrpc_error(&v);
        assert_eq!(
            nested.data,
            Some(serde_json::json!({
                "requiredCapabilities": { "elicitation": { "url": {} } }
            }))
        );
    }

    #[test]
    fn resource_not_found_carries_its_uri_on_every_revision() {
        for v in crate::ProtocolVersion::SUPPORTED {
            let err = McpError::resource_not_found("mem://gone").to_jsonrpc_error(v);
            assert_eq!(
                err.data,
                Some(serde_json::json!({ "uri": "mem://gone" })),
                "{v:?}"
            );
            assert_eq!(err.message, "resource not found: mem://gone");
        }
    }

    fn samples() -> Vec<McpError> {
        vec![
            McpError::internal("x"),
            McpError::invalid_params("x"),
            McpError::invalid_request("x"),
            McpError::method_not_found("x"),
            McpError::resource_not_found("mem://gone"),
            McpError::permission_denied("x"),
            McpError::insufficient_scope(["files:read", "files:write"]),
            McpError::header_mismatch("x"),
            McpError::missing_required_capability("elicitation.url"),
            McpError::missing_required_capability("sampling"),
            McpError::unsupported_protocol_version(Some("2099-01-01"), vec!["2025-11-25".into()]),
            McpError::unsupported_protocol_version(None::<String>, vec!["2026-07-28".into()]),
            McpError::rpc(-32005, "quota exceeded")
                .with_data(serde_json::json!({ "retryAfterMs": 500 })),
        ]
    }

    /// Relaying an error on the revision it was sent on changes nothing.
    /// "Implementations of this protocol version MUST NOT emit" `-32002`,
    /// `-32042` or an undefined `-32020..-32099` code on `2026-07-28`; the
    /// stateful revisions still get them as sent.
    #[test]
    fn codes_2026_forbids_are_never_emitted_on_it() {
        use crate::ProtocolVersion as V;
        let rpc = |code| McpError::rpc(code, "relayed");
        assert_eq!(
            rpc(-32002).jsonrpc_code(&V::V2026_07_28),
            codes::INVALID_PARAMS
        );
        assert_eq!(
            rpc(-32042).jsonrpc_code(&V::V2026_07_28),
            codes::INTERNAL_ERROR
        );
        assert_eq!(
            rpc(-32050).jsonrpc_code(&V::V2026_07_28),
            codes::INTERNAL_ERROR
        );
        assert_eq!(rpc(-32021).jsonrpc_code(&V::V2026_07_28), -32021);
        assert_eq!(rpc(-31000).jsonrpc_code(&V::V2026_07_28), -31000);
        assert_eq!(rpc(-32042).jsonrpc_code(&V::V2025_11_25), -32042);
        assert_eq!(rpc(-32002).jsonrpc_code(&V::V2025_11_25), -32002);
    }

    #[test]
    fn from_jsonrpc_is_lossless_on_the_same_revision() {
        for v in crate::ProtocolVersion::SUPPORTED {
            for err in samples() {
                let wire = err.to_jsonrpc_error(v);
                let relayed = McpError::from_jsonrpc(&wire, v).to_jsonrpc_error(v);
                assert_eq!(relayed, wire, "{err:?} on {v:?}");
            }
        }
    }

    /// The version-split codes come back named, so a relay to a peer on
    /// another revision sends that revision's code.
    #[test]
    fn from_jsonrpc_translates_version_split_codes() {
        use crate::ProtocolVersion as V;
        let modern = McpError::resource_not_found("mem://gone").to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(modern.code, codes::INVALID_PARAMS);
        let back = McpError::from_jsonrpc(&modern, &V::V2026_07_28);
        assert_eq!(back, McpError::resource_not_found("mem://gone"));
        assert_eq!(
            back.jsonrpc_code(&V::V2025_11_25),
            codes::LEGACY_RESOURCE_NOT_FOUND
        );

        let missing = McpError::missing_required_capability("elicitation.url")
            .to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(
            McpError::from_jsonrpc(&missing, &V::V2026_07_28).jsonrpc_code(&V::V2025_11_25),
            codes::INVALID_PARAMS,
            "stateful revisions have no -32021"
        );

        // A plain Invalid Params isn't mistaken for a missing resource.
        let plain = McpError::invalid_params("bad").to_jsonrpc_error(&V::V2026_07_28);
        let plain = McpError::from_jsonrpc(&plain, &V::V2026_07_28);
        assert!(matches!(
            plain.kind(),
            McpErrorKind::Rpc { code } if *code == codes::INVALID_PARAMS
        ));
        // Several missing capabilities can't be one path: kept verbatim.
        let several = crate::JsonRpcError {
            code: codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            message: "missing".into(),
            data: Some(serde_json::json!({
                "requiredCapabilities": { "sampling": {}, "elicitation": {} }
            })),
        };
        assert!(matches!(
            McpError::from_jsonrpc(&several, &V::V2026_07_28).kind(),
            McpErrorKind::Rpc { .. }
        ));
    }

    #[test]
    fn unsupported_version_carries_the_required_data() {
        let err = McpError::unsupported_protocol_version(
            None::<String>,
            vec!["2025-11-25".into(), "2026-07-28".into()],
        )
        .to_jsonrpc_error(&crate::ProtocolVersion::V2026_07_28);
        assert_eq!(err.code, codes::UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(
            err.data,
            Some(serde_json::json!({
                "supported": ["2025-11-25", "2026-07-28"],
                "requested": "",
            }))
        );
    }

    #[test]
    fn retryable_classification() {
        assert!(McpError::timeout("x").is_retryable());
        assert!(McpError::transport("x").is_retryable());
        assert!(!McpError::internal("x").is_retryable());
    }

    /// Data attached to a named error rides beside it: every revision still
    /// gets that error's own code, message and status, an internal error is
    /// still redacted, and the spec's own `data` survives.
    #[test]
    fn attached_data_keeps_the_error_it_is_attached_to() {
        use crate::ProtocolVersion as V;
        use serde_json::json;
        let extra = json!({ "hint": "check the spelling" });

        // An `Rpc` takes data as is; every named error keeps its variant.
        for error in samples()
            .into_iter()
            .filter(|e| !matches!(e.kind(), McpErrorKind::Rpc { .. }))
        {
            let with = error.clone().with_data(extra.clone());
            assert_eq!(with.kind(), error.kind(), "{error:?}");
            assert_eq!(with.message(), error.message(), "{error:?}");
            assert_eq!(with.http_status(), error.http_status(), "{error:?}");
            assert_eq!(with.is_retryable(), error.is_retryable(), "{error:?}");
            assert_eq!(with.to_string(), error.to_string(), "{error:?}");
            for v in [V::V2025_06_18, V::V2025_11_25, V::V2026_07_28] {
                let (bare, wire) = (error.to_jsonrpc_error(&v), with.to_jsonrpc_error(&v));
                assert_eq!(wire.code, bare.code, "{error:?} on {v:?}");
                assert_eq!(wire.message, bare.message, "{error:?} on {v:?}");
                let data = wire.data.expect("attached data is sent");
                assert_eq!(data["hint"], extra["hint"], "{error:?} on {v:?}");
                if let Some(serde_json::Value::Object(spec)) = bare.data {
                    for (key, value) in spec {
                        assert_eq!(data[&key], value, "{error:?} on {v:?} lost {key}");
                    }
                }
            }
        }

        let gone = McpError::resource_not_found("mem://gone").with_data(extra.clone());
        assert_eq!(
            gone.jsonrpc_code(&V::V2025_11_25),
            codes::LEGACY_RESOURCE_NOT_FOUND
        );
        assert_eq!(gone.jsonrpc_code(&V::V2026_07_28), codes::INVALID_PARAMS);

        let internal = McpError::internal("db password rejected").with_data(extra.clone());
        assert_eq!(internal.internal_detail(), Some("db password rejected"));
        assert_eq!(
            internal.to_jsonrpc_error(&V::V2026_07_28).message,
            "Internal error"
        );

        // The spec's members win a clash; data that isn't an object can't
        // sit beside them, and an error with no spec data sends it as is.
        let clash = McpError::insufficient_scope(["admin"])
            .with_data(json!({ "requiredScopes": ["nothing"], "realm": "ops" }));
        assert_eq!(
            clash.to_jsonrpc_error(&V::V2026_07_28).data,
            Some(json!({ "requiredScopes": ["admin"], "realm": "ops" }))
        );
        let scalar = McpError::resource_not_found("mem://gone").with_data(json!(7));
        assert_eq!(
            scalar.to_jsonrpc_error(&V::V2026_07_28).data,
            Some(json!({ "uri": "mem://gone" }))
        );
        assert_eq!(
            McpError::permission_denied("no")
                .with_data(json!(7))
                .to_jsonrpc_error(&V::V2026_07_28)
                .data,
            Some(json!(7))
        );

        // Attaching again replaces; the sentinel takes none.
        let twice = McpError::timeout("slow")
            .with_data(json!(1))
            .with_data(json!(2));
        assert_eq!(twice.to_jsonrpc_error(&V::V2026_07_28).data, Some(json!(2)));
        assert_eq!(
            McpError::input_required().with_data(json!(1)),
            McpError::input_required()
        );
    }

    /// `with_message` puts words in place of a structured kind's identifier
    /// without touching what a client branches on: the kind, its code on
    /// every revision, and the spec's `data`. Unchanged, every error reads
    /// as it did.
    #[test]
    fn a_custom_message_keeps_the_kind_and_its_wire_shape() {
        use crate::ProtocolVersion as V;
        for error in samples() {
            let said = error.clone().with_message("in words");
            assert_eq!(said.kind(), error.kind(), "{error:?}");
            assert_eq!(said.message(), "in words");
            assert!(said.to_string().ends_with("in words"), "{said}");
            assert_eq!(said.http_status(), error.http_status(), "{error:?}");
            for v in [V::V2025_06_18, V::V2025_11_25, V::V2026_07_28] {
                let (bare, wire) = (error.to_jsonrpc_error(&v), said.to_jsonrpc_error(&v));
                assert_eq!(wire.code, bare.code, "{error:?} on {v:?}");
                assert_eq!(wire.data, bare.data, "{error:?} on {v:?}");
            }
        }

        let gone = McpError::resource_not_found("vault://main/todo.md");
        assert_eq!(gone.to_string(), "resource not found: vault://main/todo.md");
        let said = gone.with_message("no note `todo.md` in vault `main`");
        assert_eq!(
            said.to_string(),
            "resource not found: no note `todo.md` in vault `main`"
        );
        assert_eq!(
            said.to_jsonrpc_error(&V::V2025_11_25).data,
            Some(serde_json::json!({ "uri": "vault://main/todo.md" }))
        );
        assert_eq!(
            McpError::insufficient_scope(["a", "b"]).to_string(),
            "insufficient scope: requires a, b"
        );
    }

    /// A gateway relaying a TurboMCP server's resource-not-found keeps the
    /// words it was sent with, on both numberings.
    #[test]
    fn a_relayed_resource_not_found_keeps_its_message() {
        use crate::ProtocolVersion as V;
        let sent = McpError::resource_not_found("mem://x").with_message("x was archived");
        for v in [V::V2025_11_25, V::V2026_07_28] {
            let back = McpError::from_jsonrpc(&sent.to_jsonrpc_error(&v), &v);
            assert_eq!(back, sent, "on {v:?}");
        }
        let plain = McpError::resource_not_found("mem://x");
        for v in [V::V2025_11_25, V::V2026_07_28] {
            let back = McpError::from_jsonrpc(&plain.to_jsonrpc_error(&v), &v);
            assert_eq!(back, plain, "on {v:?}");
        }
    }

    /// Every kind has its own name: a client branching on `errorKind` can't
    /// mistake one for another.
    #[test]
    fn kind_names_are_distinct() {
        let mut kinds: Vec<McpErrorKind> = samples().iter().map(|e| e.kind().clone()).collect();
        kinds.extend([
            McpErrorKind::ToolNotFound("t".into()),
            McpErrorKind::ToolExecutionFailed { tool: "t".into() },
            McpErrorKind::Authentication,
            McpErrorKind::Timeout,
            McpErrorKind::Transport,
            McpErrorKind::Unavailable,
            McpErrorKind::InputRequired,
        ]);
        let mut names: Vec<&str> = kinds.iter().map(McpErrorKind::name).collect();
        names.sort_unstable();
        names.dedup();
        // `samples` has two of each of two kinds.
        assert_eq!(names.len(), 18, "{names:?}");
        assert!(
            names
                .iter()
                .all(|n| n.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        );
    }
}
