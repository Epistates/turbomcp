//! The service-layer error type. A user [`McpError`](turbomcp_core::McpError)
//! becomes a wire error through `McpError::to_jsonrpc_error`, in core.

use turbomcp_core::codec::CodecError;
use turbomcp_core::{JsonRpcError, JsonRpcResponse, RequestId};

/// Errors at the service/transport boundary — *not* normal protocol responses.
///
/// A user handler returning `Err(McpError)` is **not** a `ProtocolError`: it
/// becomes a JSON-RPC error response inside the `Ok` arm of the service (see
/// `McpError::to_jsonrpc_error`), and so do protocol refusals such as an
/// unsupported version. `ProtocolError` is for what fails around the request:
/// a malformed frame, an unknown session, a dead transport, shutdown, or a
/// failure in the machinery itself.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProtocolError {
    /// A frame could not be parsed (JSON-RPC `-32700`).
    #[error("parse error: {0}")]
    Parse(String),
    /// The request referenced a session this server does not know — expired,
    /// evicted, or never created. Per the `2025-11-25` Streamable HTTP spec the
    /// HTTP transport answers this with `404 Not Found`, prompting the client
    /// to re-`initialize`.
    #[error("unknown session: {0}")]
    UnknownSession(String),
    /// The underlying transport failed (connection closed, I/O error).
    #[error("transport error: {0}")]
    Transport(String),
    /// The server is draining and will not accept new work.
    #[error("server is shutting down")]
    ServerShuttingDown,
    /// Something the server depends on is down or full (a session backend
    /// outage, the session table at capacity). Temporary: the HTTP transport
    /// answers `503` + `Retry-After`. Not [`UnknownSession`](Self::UnknownSession),
    /// whose `404` sends every client to re-`initialize` at once, against a
    /// store that is already struggling.
    #[error("service unavailable: {0}")]
    Unavailable(String),
    /// This caller holds its share of something bounded (its quota of
    /// sessions, say) and must release some or wait. The HTTP transport
    /// answers `429` + `Retry-After`; unlike [`Unavailable`](Self::Unavailable)
    /// the server is fine and other callers are unaffected.
    #[error("rate limited: {0}")]
    RateLimited(String),
    /// An unexpected internal failure (`-32603`).
    #[error("internal error: {0}")]
    Internal(String),
}

impl ProtocolError {
    /// The JSON-RPC error code for this condition.
    #[must_use]
    pub fn jsonrpc_code(&self) -> i32 {
        match self {
            Self::Parse(_) => turbomcp_core::codes::PARSE_ERROR,
            Self::UnknownSession(_) => turbomcp_core::codes::NO_ACTIVE_SESSION,
            // `-32000` is the implementation-defined floor.
            Self::Transport(_)
            | Self::ServerShuttingDown
            | Self::Unavailable(_)
            | Self::RateLimited(_) => turbomcp_core::codes::SERVER_ERROR,
            Self::Internal(_) => turbomcp_core::codes::INTERNAL_ERROR,
        }
    }

    /// Render this error as a JSON-RPC error response for `id`.
    ///
    /// Used when the error is still answerable on the wire (e.g. version
    /// mismatch on a request). Pure transport death has no response.
    #[must_use]
    pub fn into_response(self, id: RequestId) -> JsonRpcResponse {
        JsonRpcResponse::error(id, self.to_jsonrpc_error())
    }

    /// This error as a JSON-RPC error object, as the client sees it.
    ///
    /// An internal failure, a transport failure or an unavailable dependency
    /// gets a generic message: its text is whatever the code that failed
    /// wrote (a layer wrapping a database puts its connection string there),
    /// which belongs in the server's log, so log `self` beside the answer.
    /// The other conditions are the client's to act on, and keep their text.
    #[must_use]
    pub fn to_jsonrpc_error(&self) -> JsonRpcError {
        let message = match self {
            Self::Internal(_) => "internal error".to_owned(),
            Self::Transport(_) => "transport error".to_owned(),
            Self::Unavailable(_) => "service temporarily unavailable".to_owned(),
            _ => self.to_string(),
        };
        JsonRpcError {
            code: self.jsonrpc_code(),
            message,
            data: None,
        }
    }
}

/// An [`McpError`](turbomcp_core::McpError) met while setting a server up or
/// running it (a mount that collides, a preflight that fails), so a `main`
/// that serves can use `?` on both. A transport failure stays one; anything
/// else is [`Internal`](ProtocolError::Internal), with the error's text.
impl From<turbomcp_core::McpError> for ProtocolError {
    fn from(e: turbomcp_core::McpError) -> Self {
        match e.without_data() {
            turbomcp_core::McpError::Transport(message) => Self::Transport(message.clone()),
            _ => Self::Internal(e.to_string()),
        }
    }
}

impl From<CodecError> for ProtocolError {
    fn from(e: CodecError) -> Self {
        // Both encode and decode failures surface as parse errors at the
        // protocol boundary — the frame could not be turned into/from a value.
        ProtocolError::Parse(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbomcp_core::McpError;

    #[test]
    fn an_mcp_error_converts_for_a_serving_main() {
        fn mount() -> Result<(), McpError> {
            Err(McpError::invalid_params("the prefix `a` is mounted twice"))
        }
        fn main_like() -> Result<(), ProtocolError> {
            mount()?;
            Ok(())
        }
        let err = main_like().unwrap_err();
        assert!(
            matches!(&err, ProtocolError::Internal(m) if m.contains("mounted twice")),
            "{err:?}"
        );
        assert!(matches!(
            ProtocolError::from(McpError::transport("gone")),
            ProtocolError::Transport(m) if m == "gone"
        ));
    }
}
