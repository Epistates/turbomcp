//! Client-side error model.
//!
//! A client call fails in one of a few visible ways: the peer answered with a
//! JSON-RPC error, the connection went away, the call timed out, or a
//! successful result didn't deserialize into the type the typed API expected.
//! These are distinct enough to branch on, so they're separate variants rather
//! than one stringly error.

use serde::de::DeserializeOwned;
use serde_json::Value;
use turbomcp_core::{JsonRpcError, McpError, ProtocolVersion};

/// The result of a client RPC.
pub type ClientResult<T> = Result<T, ClientError>;

/// Decode `value` as `T`, naming where it failed. serde_json's own message has
/// no location for a value already parsed, and an untagged enum's has no field
/// either, so a bad second content block read "data did not match any variant
/// of untagged enum ContentBlock"; this reads `content[1]: …`.
pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> ClientResult<T> {
    serde_path_to_error::deserialize(value).map_err(|e| {
        let path = e.path().to_string();
        let inner = e.into_inner();
        ClientError::Decode(if path == "." {
            inner.to_string()
        } else {
            format!("{path}: {inner}")
        })
    })
}

/// A failure issuing or completing a client request.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// HTTP failure including a protocol error and authorization/retry headers.
    #[error(transparent)]
    Http(Box<turbomcp_service::HttpFailure>),
    /// The server answered with a JSON-RPC error object.
    #[error("server error {}: {}", .0.code, .0.message)]
    Rpc(JsonRpcError),

    /// The connection is gone — the transport closed or the connection actor
    /// stopped — so the request can never complete.
    #[error("client connection closed")]
    Closed,
    /// The transport refused to send a message, which closed the
    /// connection: a credential it won't send over cleartext `http`, say.
    /// Every request waiting when that happened fails with this.
    #[error("transport error: {0}")]
    Transport(String),

    /// A typed method is not available on the negotiated protocol revision.
    #[error("`{method}` is not available in {revision}; {instead}")]
    Unsupported {
        /// The attempted method.
        method: String,
        /// The negotiated revision.
        revision: ProtocolVersion,
        /// What to use instead.
        instead: String,
    },

    /// The server did not advertise a capability a typed method requires.
    #[error(
        "this server did not declare `{capability}`, so `{method}` is not available on this connection"
    )]
    CapabilityMissing {
        /// The missing capability path.
        capability: String,
        /// The method that requires it.
        method: String,
    },

    /// A task finished in the cancelled state.
    #[error("task `{task_id}` was cancelled")]
    TaskCancelled {
        /// The cancelled task.
        task_id: String,
    },

    /// A server-to-client input request could not be answered.
    #[error("input handler for `{key}` ({method}) failed: {source}")]
    InputHandler {
        /// The request key (or task id when the whole task needs a handler).
        key: String,
        /// The server request method.
        method: String,
        /// The handler's JSON-RPC error.
        source: Box<JsonRpcError>,
    },

    /// An MRTR input loop exceeded its round budget.
    #[error("MRTR did not converge after {rounds} rounds")]
    MrtrExhausted {
        /// Number of rounds attempted.
        rounds: usize,
    },

    /// A `list_all_*` helper refused an unsafe pagination sequence.
    #[error("{method} pagination failed: {kind} (limit {limit})")]
    Pagination {
        /// The list method.
        method: String,
        /// The limit that applied.
        limit: usize,
        /// Why pagination stopped.
        kind: PaginationFailure,
    },

    /// No response arrived within the configured request timeout.
    #[error("request timed out")]
    Timeout,
    /// The caller cancelled the call (`CallOptions::with_cancellation`). The server
    /// was told to stop.
    #[error("request cancelled")]
    Cancelled,

    /// The response stream ended before the response arrived (a proxy idle
    /// timeout, a load balancer drain). The request may or may not have run;
    /// reads and lists are re-issued once automatically, `tools/call` is not.
    #[error("the response stream closed before the response arrived")]
    StreamLost,

    /// A successful result could not be deserialized into the expected type.
    #[error("could not decode result: {0}")]
    Decode(String),

    /// The connection could not be established or negotiated (handshake,
    /// version, capability mismatch).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The handshake could not negotiate a revision both peers speak.
    #[error(
        "`{method}` could not negotiate a protocol revision: requested {requested}, server supports {supported:?}"
    )]
    VersionNegotiation {
        /// Handshake method that failed (`server/discover` or `initialize`).
        method: String,
        /// Revision this client asked for.
        requested: ProtocolVersion,
        /// Revisions the server said it serves, or the revision it selected.
        supported: Vec<ProtocolVersion>,
    },

    /// A tool's successful result broke its own declared `outputSchema`
    /// (or omitted the `structuredContent` the schema promises).
    #[error("tool `{tool}` returned a result that violates its outputSchema: {reason}")]
    OutputSchema {
        /// The tool that was called.
        tool: String,
        /// What the validator objected to.
        reason: String,
    },

    /// The server process could not be started: the command doesn't exist
    /// (`NotFound`), isn't executable, or its stdio couldn't be piped.
    #[error("could not start the server process: {0}")]
    Spawn(#[source] std::io::Error),

    /// The server process exited before the handshake finished. `stderr` is
    /// the end of what it wrote there, when its stderr was piped (sanitized,
    /// at most 4 KiB).
    #[error(
        "the server process exited during the handshake ({status}){}",
        .stderr.as_deref().map(|tail| format!(": {tail}")).unwrap_or_default()
    )]
    ServerExited {
        /// How the process ended.
        status: std::process::ExitStatus,
        /// The end of its stderr, if it was piped and said anything.
        stderr: Option<String>,
    },

    /// The client was configured inconsistently (two extensions claiming one
    /// notification, say), found before anything was sent.
    #[error("client configuration error: {0}")]
    Config(String),

    /// A tool's arguments didn't serialize to a JSON object, so the call was
    /// never sent.
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),

    /// The tool ran and reported a failure (`isError`), from a call that
    /// treats one as an error
    /// ([`Client::call_tool_as`](crate::Client::call_tool_as)). The result
    /// carries what the tool said.
    #[error(
        "tool `{tool}` failed{}",
        .result.text_content().map(|text| format!(": {text}")).unwrap_or_default()
    )]
    ToolError {
        /// The tool that was called.
        tool: String,
        /// Its result, with `is_error` set.
        result: Box<turbomcp_protocol::neutral::CallToolResult>,
    },
}

impl ClientError {
    /// The JSON-RPC error this call returned, if the failure was an error
    /// response (rather than a transport/timeout/decode failure).
    #[must_use]
    pub fn as_rpc(&self) -> Option<&JsonRpcError> {
        match self {
            Self::Rpc(e) => Some(e),
            Self::Http(e) => e.rpc.as_ref(),
            _ => None,
        }
    }

    /// The JSON-RPC error code, if this was an error response.
    #[must_use]
    pub fn rpc_code(&self) -> Option<i32> {
        self.as_rpc().map(|e| e.code)
    }

    /// This failure as an [`McpError`], for a server relaying a call it made
    /// to another server. `version` is the revision the *other* server
    /// speaks ([`Client::protocol_version`](crate::Client::protocol_version)).
    ///
    /// An error response comes back through
    /// [`McpError::from_jsonrpc`]: unchanged, except that the codes that
    /// differ by revision are named, so relaying one to a client on another
    /// revision sends that revision's code. Timeouts, dead connections and
    /// HTTP auth refusals become their `McpError` kinds; anything else
    /// (a result that wouldn't decode, a local refusal) is internal.
    #[must_use]
    pub fn to_mcp_error(&self, version: &ProtocolVersion) -> McpError {
        if let Some(rpc) = self.as_rpc() {
            return McpError::from_jsonrpc(rpc, version);
        }
        match self {
            Self::Http(failure) => match failure.status {
                401 => McpError::authentication(failure.to_string()),
                403 => McpError::permission_denied(failure.to_string()),
                _ => McpError::transport(failure.to_string()),
            },
            Self::Timeout => McpError::timeout(self.to_string()),
            Self::Closed | Self::StreamLost | Self::Transport(_) => {
                McpError::transport(self.to_string())
            }
            Self::InvalidArguments(why) => McpError::invalid_params(why.clone()),
            Self::Unsupported { method, .. } => McpError::method_not_found(method.clone()),
            Self::CapabilityMissing { method, .. } => McpError::method_not_found(method.clone()),
            Self::TaskCancelled { task_id } => McpError::rpc(
                turbomcp_core::codes::INTERNAL_ERROR,
                format!("task `{task_id}` was cancelled"),
            ),
            Self::InputHandler { source, .. } => McpError::from_jsonrpc(source, version),
            Self::MrtrExhausted { .. } | Self::Pagination { .. } => {
                McpError::internal(self.to_string())
            }
            Self::VersionNegotiation {
                requested,
                supported,
                ..
            } => McpError::unsupported_protocol_version(
                Some(requested.as_str()),
                supported
                    .iter()
                    .map(|version| version.as_str().to_owned())
                    .collect(),
            ),
            Self::ToolError { tool, result } => McpError::tool_execution_failed(
                tool.clone(),
                result.text_content().unwrap_or_default(),
            ),
            _ => McpError::internal(self.to_string()),
        }
    }
}

/// Why a `list_all_*` helper stopped following cursors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PaginationFailure {
    /// The server repeated a cursor it already returned.
    CursorDidNotAdvance,
    /// The helper reached its page cap.
    PageLimitExceeded,
    /// The helper reached its item cap.
    ItemLimitExceeded,
}

impl core::fmt::Display for PaginationFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::CursorDidNotAdvance => f.write_str("the server repeated a cursor"),
            Self::PageLimitExceeded => f.write_str("the page limit was exceeded"),
            Self::ItemLimitExceeded => f.write_str("the item limit was exceeded"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbomcp_core::McpErrorKind;
    use turbomcp_core::codes;
    use turbomcp_protocol::v2026_07_28::types as v0728;

    #[test]
    fn a_decode_failure_names_where_it_failed() {
        let result = serde_json::json!({
            "content": [
                { "type": "text", "text": "fine" },
                { "type": "image", "data": "AAAA" }
            ],
            "resultType": "complete"
        });
        let Err(ClientError::Decode(why)) = decode::<v0728::CallToolResult>(result) else {
            panic!("an image block without a mimeType decoded");
        };
        assert!(why.starts_with("content[1]: "), "{why}");
    }

    /// A gateway relaying a `2026-07-28` server's refusal to a `2025-11-25`
    /// client sends that client's code for it.
    #[test]
    fn an_error_response_relays_with_the_callers_revision() {
        let upstream = ClientError::Rpc(
            McpError::resource_not_found("mem://gone")
                .to_jsonrpc_error(&ProtocolVersion::V2026_07_28),
        );
        let relayed = upstream.to_mcp_error(&ProtocolVersion::V2026_07_28);
        assert_eq!(relayed, McpError::resource_not_found("mem://gone"));
        assert_eq!(
            relayed.jsonrpc_code(&ProtocolVersion::V2025_11_25),
            codes::LEGACY_RESOURCE_NOT_FOUND
        );
    }

    #[test]
    fn failures_without_a_response_become_their_kinds() {
        let v = ProtocolVersion::V2026_07_28;
        assert!(matches!(
            ClientError::Timeout.to_mcp_error(&v),
            e if matches!(e.kind(), McpErrorKind::Timeout)
        ));
        assert!(matches!(
            ClientError::Closed.to_mcp_error(&v),
            e if matches!(e.kind(), McpErrorKind::Transport)
        ));
        let unauthorized = ClientError::Http(Box::new(
            turbomcp_service::HttpFailure::new(401, "unauthorized").with_www_authenticate("Bearer"),
        ));
        assert!(matches!(
            unauthorized.to_mcp_error(&v),
            e if matches!(e.kind(), McpErrorKind::Authentication)
        ));
        assert!(matches!(
            ClientError::Decode("x".into()).to_mcp_error(&v),
            e if matches!(e.kind(), McpErrorKind::Internal)
        ));
    }
}
