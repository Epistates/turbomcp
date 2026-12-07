//! Unified error type for TurboMCP v4.
//!
//! [`McpError`] is the single user-facing error type across the SDK
//! (`McpResult<T> = Result<T, McpError>`). It carries the canonical
//! `McpError → JSON-RPC code → HTTP status` mapping in one
//! place so handler authors never re-invent error policy.
//!
//! `no_std`: errors impl [`core::error::Error`] (stable since Rust 1.81), so no
//! `thiserror` dependency is needed and the type works on `wasm32`.

use alloc::boxed::Box;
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

/// The unified error type for TurboMCP v4.
///
/// Variants map to JSON-RPC error codes per revision via
/// [`McpError::jsonrpc_code`], which every error the SDK sends goes through.
/// [`McpError::http_status`] is a separate suggestion for an HTTP layer of
/// your own; the Streamable HTTP transport answers errors in a JSON-RPC body
/// and sets its few non-`200` statuses from the spec's rules.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum McpError {
    /// Unexpected internal failure. JSON-RPC `-32603`, HTTP 500.
    Internal(String),
    /// Malformed or invalid request parameters at the protocol level.
    /// JSON-RPC `-32602`, HTTP 400.
    InvalidParams(String),
    /// The requested method is not implemented. JSON-RPC `-32601`, HTTP 404.
    MethodNotFound(String),
    /// The named tool does not exist. JSON-RPC `-32602`, HTTP 404: every
    /// revision lists an unknown tool under Invalid Params. (`-32601` would
    /// tell the client the server has no `tools/call` at all.)
    ToolNotFound(String),
    /// A tool ran but failed. **Not a protocol error**: returned from any
    /// `tools/call` handler, `#[tool]` or hand-written, it reaches the client
    /// as `CallToolResult { isError: true }` with this text, so the model can
    /// read it and correct course.
    ToolExecutionFailed {
        /// Tool name.
        tool: String,
        /// Failure reason (becomes tool error content).
        reason: String,
    },
    /// The requested resource URI was not found. JSON-RPC `-32602`
    /// (Invalid Params — the 2026-07-28 RC moved it off `-32002`), HTTP 404.
    ResourceNotFound(String),
    /// Authentication failed or is required. JSON-RPC `-32000`, HTTP 401.
    Authentication(String),
    /// The identity is authenticated but not permitted. JSON-RPC `-32000`,
    /// HTTP 403.
    PermissionDenied(String),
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
    Timeout(String),
    /// Transport-level failure (connection closed, I/O error). JSON-RPC
    /// `-32000`, HTTP 503. Retryable.
    Transport(String),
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
    InvalidRequest(String),
    /// Any other JSON-RPC error, sent as given: a code of your own on the
    /// `-32000..-32019` floor the spec leaves to implementations, an error
    /// with a `data` payload no variant models, or an error forwarded from
    /// another server ([`from_jsonrpc`](Self::from_jsonrpc)). HTTP status
    /// follows the code. The one exception is a code `2026-07-28` forbids,
    /// which that revision gets as its nearest allowed code (see
    /// [`jsonrpc_code`](Self::jsonrpc_code)).
    ///
    /// Returned from a `#[tool]`, this is a protocol error (a JSON-RPC
    /// error response), not a tool error the model reads: the explicit way to
    /// say the call could not be made, as `-32042` URL elicitation requires.
    ///
    /// Prefer a named variant where one fits: those render the code each
    /// revision expects.
    Rpc {
        /// The JSON-RPC error code.
        code: i32,
        /// The message, sent verbatim.
        message: String,
        /// The `data` member, if any.
        data: Option<serde_json::Value>,
    },
    /// The request requires a client capability that was not advertised.
    /// JSON-RPC `-32021`, HTTP 400.
    MissingRequiredCapability(String),
    /// An HTTP header did not match the corresponding request-body value
    /// (`MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, `Mcp-Param-*`).
    /// JSON-RPC `-32020`, HTTP 400.
    HeaderMismatch(String),
    /// MRTR abort sentinel (SEP-2322): a handler asked the client for input
    /// (`ctx.client.elicit(…)`) that the request didn't carry yet. It exists
    /// so the abort can ride `?` through user code; the dispatcher intercepts
    /// it and answers an `InputRequiredResult` — it is never a user-visible
    /// error. The codes below are defensive fallbacks only.
    #[doc(hidden)]
    InputRequired,
    /// A named error with `data` of your own, from
    /// [`with_data`](Self::with_data). It answers with the named error's
    /// code, message and HTTP status on each revision, so attaching data
    /// changes only the `data` member.
    WithData(Box<McpErrorWithData>),
}

/// An [`McpError`] carrying `data` attached by [`McpError::with_data`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpErrorWithData {
    error: McpError,
    data: serde_json::Value,
}

impl McpErrorWithData {
    /// The error the data is attached to.
    #[must_use]
    pub const fn error(&self) -> &McpError {
        &self.error
    }

    /// The attached data.
    #[must_use]
    pub const fn data(&self) -> &serde_json::Value {
        &self.data
    }
}

impl McpError {
    /// Construct an [`McpError::Internal`].
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
    /// Construct an [`McpError::InvalidParams`].
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::InvalidParams(msg.into())
    }
    /// Construct an [`McpError::MethodNotFound`].
    pub fn method_not_found(msg: impl Into<String>) -> Self {
        Self::MethodNotFound(msg.into())
    }
    /// Construct an [`McpError::ToolNotFound`].
    pub fn tool_not_found(name: impl Into<String>) -> Self {
        Self::ToolNotFound(name.into())
    }
    /// Construct an [`McpError::ToolExecutionFailed`].
    pub fn tool_execution_failed(tool: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::ToolExecutionFailed {
            tool: tool.into(),
            reason: reason.into(),
        }
    }
    /// Construct an [`McpError::ResourceNotFound`].
    pub fn resource_not_found(uri: impl Into<String>) -> Self {
        Self::ResourceNotFound(uri.into())
    }
    /// Construct an [`McpError::Authentication`].
    pub fn authentication(msg: impl Into<String>) -> Self {
        Self::Authentication(msg.into())
    }
    /// Construct an [`McpError::PermissionDenied`].
    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::PermissionDenied(msg.into())
    }
    /// Construct an [`McpError::InsufficientScope`]: the operation needs
    /// `scopes`.
    pub fn insufficient_scope<I, S>(scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::InsufficientScope(scopes.into_iter().map(Into::into).collect())
    }
    /// Construct an [`McpError::Timeout`].
    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::Timeout(msg.into())
    }
    /// Construct an [`McpError::Transport`].
    pub fn transport(msg: impl Into<String>) -> Self {
        Self::Transport(msg.into())
    }
    /// Construct an [`McpError::InvalidRequest`].
    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self::InvalidRequest(msg.into())
    }
    /// Construct an [`McpError::MissingRequiredCapability`].
    #[must_use]
    pub fn missing_required_capability(capability: impl Into<String>) -> Self {
        Self::MissingRequiredCapability(capability.into())
    }
    /// Construct an [`McpError::HeaderMismatch`].
    #[must_use]
    pub fn header_mismatch(msg: impl Into<String>) -> Self {
        Self::HeaderMismatch(msg.into())
    }
    /// Construct an [`McpError::UnsupportedProtocolVersion`].
    #[must_use]
    pub fn unsupported_protocol_version(
        requested: Option<impl Into<String>>,
        supported: Vec<String>,
    ) -> Self {
        Self::UnsupportedProtocolVersion {
            requested: requested.map(Into::into),
            supported,
        }
    }
    /// Construct an [`McpError::Rpc`] with no `data`; add it with
    /// [`with_data`](Self::with_data).
    pub fn rpc(code: i32, message: impl Into<String>) -> Self {
        Self::Rpc {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Whether this error is the internal MRTR suspension sentinel.
    #[must_use]
    pub const fn is_input_required(&self) -> bool {
        matches!(self, Self::InputRequired)
    }

    /// The raw internal error detail, if this is [`McpError::Internal`].
    ///
    /// [`to_jsonrpc_error`](Self::to_jsonrpc_error) redacts internal details
    /// to `"Internal error"` on the wire; inspect this method (or `Display`)
    /// for operator logs.
    #[must_use]
    pub fn internal_detail(&self) -> Option<&str> {
        match self.without_data() {
            Self::Internal(detail) => Some(detail),
            _ => None,
        }
    }

    /// Attach `data`, the JSON-RPC error's `data` member.
    ///
    /// An [`McpError::Rpc`] takes it as is. Any other error keeps its
    /// variant inside [`McpError::WithData`], so it still answers each
    /// revision with that revision's code (`resource_not_found` is `-32002`
    /// on `2025-11-25` and `-32602` on `2026-07-28`) and an internal error is
    /// still redacted. Where the spec defines `data` for the code
    /// (`requiredScopes`, `requiredCapabilities`, `supported`, `uri`), an
    /// object's members are added beside the spec's, which win on a clash,
    /// and data that isn't an object is not sent. Attaching data again
    /// replaces it. The MRTR input-required sentinel takes no data.
    #[must_use]
    pub fn with_data(self, value: serde_json::Value) -> Self {
        match self {
            Self::Rpc { code, message, .. } => Self::Rpc {
                code,
                message,
                data: Some(value),
            },
            Self::InputRequired => Self::InputRequired,
            Self::WithData(attached) => Self::WithData(Box::new(McpErrorWithData {
                error: attached.error,
                data: value,
            })),
            error => Self::WithData(Box::new(McpErrorWithData { error, data: value })),
        }
    }

    /// This error without data attached by [`with_data`](Self::with_data):
    /// what to match on to ask which error it is.
    #[must_use]
    pub fn without_data(&self) -> &Self {
        match self {
            Self::WithData(attached) => &attached.error,
            other => other,
        }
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
    /// variants, so a gateway relaying a `2026-07-28` server's
    /// resource-not-found to a `2025-11-25` client sends `-32002`, not the
    /// `-32602` it received. Everything else comes back as
    /// [`McpError::Rpc`], exactly as sent, so relaying it changes nothing.
    #[must_use]
    pub fn from_jsonrpc(error: &crate::JsonRpcError, version: &crate::ProtocolVersion) -> Self {
        if let Some(named) = Self::named_from_jsonrpc(error, version) {
            return named;
        }
        Self::Rpc {
            code: error.code,
            message: error.message.clone(),
            data: error.data.clone(),
        }
    }

    /// The named variant a version-split or structured wire error stands for,
    /// read from its `data`. `None` when the payload doesn't say enough to
    /// rebuild it faithfully.
    fn named_from_jsonrpc(
        error: &crate::JsonRpcError,
        version: &crate::ProtocolVersion,
    ) -> Option<Self> {
        let data = error.data.as_ref()?;
        let not_found = Self::ResourceNotFound(String::new()).jsonrpc_code(version);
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
                obj.get("uri")?
                    .as_str()
                    .map(String::from)
                    .map(Self::ResourceNotFound)
            }
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY => {
                capability_path(data.get("requiredCapabilities")?)
                    .map(Self::MissingRequiredCapability)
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
                Some(Self::UnsupportedProtocolVersion {
                    requested,
                    supported,
                })
            }
            codes::SERVER_ERROR => data
                .get("requiredScopes")?
                .as_array()?
                .iter()
                .map(|v| v.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
                .map(Self::InsufficientScope),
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
    /// [`McpError::ToolExecutionFailed`] has no protocol-level code: a tool
    /// failure is a `CallToolResult { isError: true }`. It answers `-32603`
    /// only as a fallback.
    #[must_use]
    pub fn jsonrpc_code(&self, version: &crate::ProtocolVersion) -> i32 {
        // The revisions before `2026-07-28` renumbered. An unknown version
        // gets the current codes.
        let earlier = version.is_stateful();
        match self {
            Self::Internal(_) | Self::ToolExecutionFailed { .. } | Self::InputRequired => {
                codes::INTERNAL_ERROR
            }
            Self::ResourceNotFound(_) if earlier => codes::LEGACY_RESOURCE_NOT_FOUND,
            Self::MissingRequiredCapability(_) | Self::HeaderMismatch(_) if earlier => {
                codes::INVALID_PARAMS
            }
            Self::UnsupportedProtocolVersion { .. } if earlier => codes::INVALID_REQUEST,
            Self::InvalidParams(_) | Self::ResourceNotFound(_) | Self::ToolNotFound(_) => {
                codes::INVALID_PARAMS
            }
            Self::MethodNotFound(_) => codes::METHOD_NOT_FOUND,
            Self::Authentication(_)
            | Self::PermissionDenied(_)
            | Self::InsufficientScope(_)
            | Self::Timeout(_)
            | Self::Transport(_) => codes::SERVER_ERROR,
            Self::HeaderMismatch(_) => codes::HEADER_MISMATCH,
            Self::MissingRequiredCapability(_) => codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            Self::UnsupportedProtocolVersion { .. } => codes::UNSUPPORTED_PROTOCOL_VERSION,
            Self::InvalidRequest(_) => codes::INVALID_REQUEST,
            // A code sent as given, except where `2026-07-28` forbids it: a
            // relayed legacy resource-not-found becomes that revision's
            // spelling, and the rest of what it says "MUST NOT" be emitted
            // (`-32042`, and anything in `-32020..-32099` it did not define)
            // is an internal error rather than a code a peer can't read.
            Self::Rpc { code, .. } if !earlier => match *code {
                codes::LEGACY_RESOURCE_NOT_FOUND => codes::INVALID_PARAMS,
                codes::URL_ELICITATION_REQUIRED => codes::INTERNAL_ERROR,
                c if (-32099..=-32020).contains(&c)
                    && !matches!(
                        c,
                        codes::HEADER_MISMATCH
                            | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
                            | codes::UNSUPPORTED_PROTOCOL_VERSION
                    ) =>
                {
                    codes::INTERNAL_ERROR
                }
                c => c,
            },
            Self::Rpc { code, .. } => *code,
            Self::WithData(attached) => attached.error.jsonrpc_code(version),
        }
    }

    /// This error as the JSON-RPC error object `version` expects: its code
    /// ([`jsonrpc_code`](Self::jsonrpc_code)), its message, and the `data` the
    /// spec requires for the codes that carry one.
    ///
    /// **Safe by default:** [`McpError::Internal`] is redacted to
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
        let message = match self.without_data() {
            Self::Internal(_) => alloc::string::String::from("Internal error"),
            other => other.to_string(),
        };
        crate::JsonRpcError {
            code: self.jsonrpc_code(version),
            message,
            data: self.data(),
        }
    }

    /// Like [`to_jsonrpc_error`](Self::to_jsonrpc_error), but includes the full
    /// [`Display`](core::fmt::Display) text of [`McpError::Internal`] on the
    /// wire. Intended for local development and testing, not untrusted
    /// production traffic.
    #[must_use]
    pub fn to_jsonrpc_error_verbose(
        &self,
        version: &crate::ProtocolVersion,
    ) -> crate::JsonRpcError {
        crate::JsonRpcError {
            code: self.jsonrpc_code(version),
            message: self.to_string(),
            data: self.data(),
        }
    }

    /// The spec-mandated `error.data` for the errors that carry one.
    fn data(&self) -> Option<serde_json::Value> {
        use serde_json::json;
        match self {
            Self::ResourceNotFound(uri) => Some(json!({ "uri": uri })),
            // `MissingRequiredClientCapabilityError` names what the client
            // failed to declare as a `ClientCapabilities` object it can merge
            // into its own declaration and retry. Dotted sub-capabilities
            // (`elicitation.url`) fold into nested objects, while reverse-DNS
            // extension identifiers (`extensions.io.modelcontextprotocol/ui`)
            // keep the extension id intact as a single key under `extensions`.
            Self::MissingRequiredCapability(capability) => {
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
            Self::UnsupportedProtocolVersion {
                requested,
                supported,
            } => Some(json!({
                "supported": supported,
                "requested": requested.as_deref().unwrap_or(""),
            })),
            Self::InsufficientScope(scopes) => Some(json!({ "requiredScopes": scopes })),
            Self::Rpc { data, .. } => data.clone(),
            Self::WithData(attached) => Some(match (attached.error.data(), &attached.data) {
                (Some(serde_json::Value::Object(mut spec)), serde_json::Value::Object(own)) => {
                    for (key, value) in own {
                        spec.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                    serde_json::Value::Object(spec)
                }
                (Some(spec), _) => spec,
                (None, own) => own.clone(),
            }),
            _ => None,
        }
    }

    /// The HTTP status equivalent for this variant.
    ///
    /// An embedder affordance: the bundled Streamable HTTP transport never
    /// calls this — a handler's `McpError` renders as a JSON-RPC error *body*
    /// over HTTP 200, per spec. Use it when surfacing `McpError` through your
    /// own HTTP layer (REST gateways, health/admin endpoints, custom
    /// authenticators).
    #[must_use]
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Internal(_) | Self::InputRequired => 500,
            Self::InvalidParams(_)
            | Self::InvalidRequest(_)
            | Self::UnsupportedProtocolVersion { .. }
            | Self::MissingRequiredCapability(_)
            | Self::HeaderMismatch(_) => 400,
            Self::Rpc { code, .. } => match *code {
                codes::METHOD_NOT_FOUND | codes::LEGACY_RESOURCE_NOT_FOUND => 404,
                codes::PARSE_ERROR
                | codes::INVALID_REQUEST
                | codes::INVALID_PARAMS
                | codes::HEADER_MISMATCH
                | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
                | codes::UNSUPPORTED_PROTOCOL_VERSION => 400,
                _ => 500,
            },
            Self::MethodNotFound(_) | Self::ToolNotFound(_) | Self::ResourceNotFound(_) => 404,
            Self::ToolExecutionFailed { .. } => 200,
            Self::Authentication(_) => 401,
            Self::PermissionDenied(_) | Self::InsufficientScope(_) => 403,
            Self::Timeout(_) => 504,
            Self::Transport(_) => 503,
            Self::WithData(attached) => attached.error.http_status(),
        }
    }

    /// Whether a caller may reasonably retry after this error.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self.without_data(), Self::Timeout(_) | Self::Transport(_))
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Internal(m) => write!(f, "internal error: {m}"),
            Self::InvalidParams(m) => write!(f, "invalid params: {m}"),
            Self::MethodNotFound(m) => write!(f, "method not found: {m}"),
            Self::ToolNotFound(m) => write!(f, "tool not found: {m}"),
            Self::ToolExecutionFailed { tool, reason } => {
                write!(f, "tool '{tool}' failed: {reason}")
            }
            Self::ResourceNotFound(m) => write!(f, "resource not found: {m}"),
            Self::Authentication(m) => write!(f, "authentication error: {m}"),
            Self::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            Self::InsufficientScope(scopes) => {
                write!(f, "insufficient scope: requires {}", scopes.join(", "))
            }
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Transport(m) => write!(f, "transport error: {m}"),
            Self::UnsupportedProtocolVersion {
                requested,
                supported,
            } => {
                let requested = requested.as_deref().unwrap_or("none");
                write!(
                    f,
                    "unsupported protocol version {requested}; supported: {}",
                    supported.join(", ")
                )
            }
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::Rpc { message, .. } => f.write_str(message),
            Self::MissingRequiredCapability(m) => {
                write!(f, "missing required capability: {m}")
            }
            Self::HeaderMismatch(m) => write!(f, "header mismatch: {m}"),
            Self::InputRequired => write!(f, "input required (unintercepted MRTR abort)"),
            Self::WithData(attached) => attached.error.fmt(f),
        }
    }
}

impl core::error::Error for McpError {}

/// A `requiredCapabilities` object with exactly one leaf, as the dotted path
/// [`McpError::MissingRequiredCapability`] carries (`{"elicitation":{"url":{}}}`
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
        Self::Internal(e.to_string())
    }
}

impl McpError {
    /// An [`McpError::Internal`] carrying `error` and every cause behind it
    /// (`outer: cause: root`), so `?` on a library error keeps the chain the
    /// operator needs. The client doesn't see the text by default: a server
    /// masks it with a reference and logs it
    /// (`ServerBuilder::with_verbose_internal_errors` sends it instead), and
    /// [`to_jsonrpc_error`](Self::to_jsonrpc_error) outside a server redacts
    /// it to `"Internal error"`.
    #[must_use]
    pub fn from_error(error: &(dyn core::error::Error + 'static)) -> Self {
        use core::fmt::Write as _;
        let mut text = alloc::string::ToString::to_string(error);
        let mut cause = error.source();
        while let Some(next) = cause {
            let _ = write!(text, ": {next}");
            cause = next.source();
        }
        Self::Internal(text)
    }
}

/// An I/O failure in a handler (`std::fs::read(path)?`): a timeout is
/// [`McpError::Timeout`], anything else [`McpError::Internal`] with its
/// causes.
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl From<std::io::Error> for McpError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::TimedOut => Self::Timeout(e.to_string()),
            _ => Self::from_error(&e),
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
        assert_eq!(
            McpError::from(io),
            McpError::Internal("disk on fire".into())
        );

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
            McpError::Internal("reading config: disk on fire".into())
        );
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "slow");
        assert!(matches!(McpError::from(timed_out), McpError::Timeout(_)));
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
            McpError::UnsupportedProtocolVersion {
                requested: Some("x".into()),
                supported: Vec::new(),
            }
            .jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32022
        );
        assert_eq!(
            McpError::MissingRequiredCapability("x".into())
                .jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32021
        );
        // `-32021` is a `2026-07-28` allocation; no older schema defines it.
        let missing = McpError::MissingRequiredCapability("x".into());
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
            McpError::HeaderMismatch("x".into()).jsonrpc_code(&crate::ProtocolVersion::LATEST),
            -32020
        );
        assert_eq!(McpError::authentication("x").http_status(), 401);
        assert_eq!(McpError::permission_denied("x").http_status(), 403);
        assert_eq!(McpError::timeout("x").http_status(), 504);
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
            McpError::HeaderMismatch("x".into()).jsonrpc_code(&V::V2026_07_28),
            codes::HEADER_MISMATCH
        );
        assert_eq!(
            McpError::HeaderMismatch("x".into()).jsonrpc_code(&V::V2025_11_25),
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
            McpError::MissingRequiredCapability("extensions.io.modelcontextprotocol/ui".into())
                .to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(
            ext_err.data,
            Some(serde_json::json!({
                "requiredCapabilities": { "extensions": { "io.modelcontextprotocol/ui": {} } }
            }))
        );
        assert_eq!(
            McpError::from_jsonrpc(&ext_err, &V::V2026_07_28),
            McpError::MissingRequiredCapability("extensions.io.modelcontextprotocol/ui".into())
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
        assert_eq!(McpError::InputRequired.http_status(), 500);
        assert_eq!(McpError::invalid_params("x").http_status(), 400);
        assert_eq!(
            McpError::UnsupportedProtocolVersion {
                requested: Some("x".into()),
                supported: Vec::new(),
            }
            .http_status(),
            400
        );
        assert_eq!(
            McpError::MissingRequiredCapability("x".into()).http_status(),
            400
        );
        assert_eq!(McpError::HeaderMismatch("x".into()).http_status(), 400);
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
        assert!(matches!(mcp, McpError::Internal(_)));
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
        let flat = McpError::MissingRequiredCapability("sampling".into()).to_jsonrpc_error(&v);
        assert_eq!(flat.code, codes::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(
            flat.data,
            Some(serde_json::json!({ "requiredCapabilities": { "sampling": {} } }))
        );
        let nested =
            McpError::MissingRequiredCapability("elicitation.url".into()).to_jsonrpc_error(&v);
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
            McpError::HeaderMismatch("x".into()),
            McpError::MissingRequiredCapability("elicitation.url".into()),
            McpError::MissingRequiredCapability("sampling".into()),
            McpError::UnsupportedProtocolVersion {
                requested: Some("2099-01-01".into()),
                supported: vec!["2025-11-25".into()],
            },
            McpError::UnsupportedProtocolVersion {
                requested: None,
                supported: vec!["2026-07-28".into()],
            },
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

        let missing = McpError::MissingRequiredCapability("elicitation.url".into())
            .to_jsonrpc_error(&V::V2026_07_28);
        assert_eq!(
            McpError::from_jsonrpc(&missing, &V::V2026_07_28).jsonrpc_code(&V::V2025_11_25),
            codes::INVALID_PARAMS,
            "stateful revisions have no -32021"
        );

        // A plain Invalid Params isn't mistaken for a missing resource.
        let plain = McpError::invalid_params("bad").to_jsonrpc_error(&V::V2026_07_28);
        assert!(matches!(
            McpError::from_jsonrpc(&plain, &V::V2026_07_28),
            McpError::Rpc {
                code: codes::INVALID_PARAMS,
                ..
            }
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
            McpError::from_jsonrpc(&several, &V::V2026_07_28),
            McpError::Rpc { .. }
        ));
    }

    #[test]
    fn unsupported_version_carries_the_required_data() {
        let err = McpError::UnsupportedProtocolVersion {
            requested: None,
            supported: vec!["2025-11-25".into(), "2026-07-28".into()],
        }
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
            .filter(|e| !matches!(e, McpError::Rpc { .. }))
        {
            let with = error.clone().with_data(extra.clone());
            assert_eq!(with.without_data(), error.without_data(), "{error:?}");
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
            McpError::InputRequired.with_data(json!(1)),
            McpError::InputRequired
        );
    }
}
