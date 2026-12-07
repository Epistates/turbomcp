//! The responses the endpoint answers with instead of dispatching.

use std::time::Duration;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use turbomcp_core::{InvalidFrame, JsonRpcResponse, ProtocolVersion, RequestId};
use turbomcp_service::ProtocolError;

/// Build an auth-challenge response: the status (400/401/403) plus the
/// `WWW-Authenticate` header. A `400` (RFC 6750 `invalid_request`, a
/// malformed `Authorization`) also carries a `-32600` JSON-RPC error with no
/// id, as every other `400` here does: a client that speaks both eras reads
/// a `400` with no body as a legacy server's and falls back to `initialize`
/// (`2026-07-28` §Backward Compatibility).
pub(super) fn challenge_response(status: u16, www_authenticate: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED);
    tracing::debug!(status = status.as_u16(), "refused: authentication");
    let header = HeaderValue::from_str(www_authenticate)
        .unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
    let mut response = if status == StatusCode::BAD_REQUEST {
        transport_error(
            status,
            None,
            turbomcp_core::codes::INVALID_REQUEST,
            "Invalid Request: a malformed Authorization header".to_owned(),
            None,
        )
    } else {
        status.into_response()
    };
    response
        .headers_mut()
        .insert(axum::http::header::WWW_AUTHENTICATE, header);
    response
}

/// `503` with `Retry-After` when the authenticator couldn't reach what it
/// checks tokens against. No `WWW-Authenticate`: nothing about the token is
/// being challenged.
pub(super) fn auth_unavailable(retry_after_secs: u64) -> Response {
    tracing::debug!("refused: authentication backend unavailable");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(
            axum::http::header::RETRY_AFTER,
            retry_after_secs.to_string(),
        )],
    )
        .into_response()
}

/// `403` for an operation that needs scopes the token lacks ("Runtime
/// Insufficient Scope Errors"): the authenticator's `WWW-Authenticate`
/// challenge, which an OAuth client answers by stepping up and retrying, and
/// the JSON-RPC error naming the scopes for one that doesn't.
pub(super) fn insufficient_scope(
    id: &RequestId,
    scopes: &[String],
    www_authenticate: &str,
) -> Response {
    // The code and data are the same on every revision.
    let error = turbomcp_core::McpError::InsufficientScope(scopes.to_vec())
        .to_jsonrpc_error(&ProtocolVersion::V2026_07_28);
    let mut response = transport_error(
        StatusCode::FORBIDDEN,
        Some(id),
        error.code,
        error.message,
        error.data,
    );
    let header = HeaderValue::from_str(www_authenticate)
        .unwrap_or_else(|_| HeaderValue::from_static("Bearer error=\"insufficient_scope\""));
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, header);
    response
}

/// `429 Too Many Requests` with a `Retry-After` header (seconds, rounded up).
pub(super) fn too_many_requests(retry_after: Duration) -> Response {
    retry_later(
        StatusCode::TOO_MANY_REQUESTS,
        retry_after,
        "rate limit exceeded",
    )
}

/// `403` + a JSON-RPC error with no id (the check runs before the body is
/// read): "the HTTP response body MAY comprise a JSON-RPC error response that
/// has no `id`".
pub(super) fn forbidden(detail: &str) -> Response {
    transport_error(
        StatusCode::FORBIDDEN,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        detail.to_owned(),
        None,
    )
}

/// `405` + `Allow` header + a JSON-RPC error. A 2026-07-28 client reads a
/// `405` whose body is a recognized JSON-RPC error as a modern server; a
/// plain-text one as a legacy HTTP+SSE server.
pub(super) fn method_not_allowed(detail: &str) -> Response {
    method_not_allowed_with_allow(detail, "POST")
}

/// `405` with an explicit `Allow` header value (e.g. `"GET, POST"` when
/// `DELETE` is unsupported on a stateful endpoint).
pub(super) fn method_not_allowed_with_allow(detail: &str, allow: &'static str) -> Response {
    let mut response = transport_error(
        StatusCode::METHOD_NOT_ALLOWED,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        detail.to_owned(),
        None,
    );
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    response
}

/// `404` for a session this endpoint doesn't have (expired, deleted, or
/// never minted): "the server MUST respond to requests containing that
/// session ID with HTTP 404 Not Found", and the client starts over with a
/// fresh `initialize`.
pub(super) fn session_not_found(id: Option<&RequestId>) -> Response {
    transport_error(
        StatusCode::NOT_FOUND,
        id,
        turbomcp_core::codes::NO_ACTIVE_SESSION,
        "session not found; initialize a new one".to_owned(),
        None,
    )
}

/// `400` for a `Last-Event-ID` naming nothing this endpoint can replay: an
/// unknown or expired stream, or one whose events after that id are gone.
/// Serving the live remainder instead would leave a silent gap. Not `404`: on
/// a request carrying a session id that means the session is gone, and a
/// client "MUST start a new session" on it, throwing away a live one.
pub(super) fn unknown_event_rejection(id: &str) -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        format!("cannot resume from event `{id}`: unknown, expired, or no longer complete"),
        None,
    )
}

/// `501` for authenticated sessions with no ownership backend to tie a
/// session to its principal.
pub(super) fn sessions_need_an_owner() -> Response {
    transport_error(
        StatusCode::NOT_IMPLEMENTED,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        "authenticated sessions require a session ownership backend".to_owned(),
        None,
    )
}

/// `504` + a JSON-RPC error: the request did not get as far as its response
/// headers within `request_timeout` (admission, authentication, the body).
/// The id is unknown here: the deadline wraps the whole handler.
pub(super) fn deadline_passed() -> Response {
    transport_error(
        StatusCode::GATEWAY_TIMEOUT,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        "the request did not reach its response within the request deadline".to_owned(),
        None,
    )
}

/// `429` for a caller already holding as many of `what` (open streams,
/// requests in flight) as one caller may.
pub(super) fn too_many_for_client(what: &str) -> Response {
    retry_later(
        StatusCode::TOO_MANY_REQUESTS,
        Duration::from_secs(1),
        &format!("too many {what} for this client"),
    )
}

/// `503 Service Unavailable` + `Retry-After`: the endpoint as a whole is
/// full. A `429` would tell the caller it had used up its own quota, which
/// it may not have.
pub(super) fn service_unavailable(message: &str) -> Response {
    retry_later(
        StatusCode::SERVICE_UNAVAILABLE,
        Duration::from_secs(1),
        message,
    )
}

fn retry_later(status: StatusCode, retry_after: Duration, message: &str) -> Response {
    // Round up to whole seconds; a sub-second wait still asks for at least 1s.
    let secs = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    let secs = secs.max(1);
    let mut response = transport_error(
        status,
        None,
        turbomcp_core::codes::SERVER_ERROR,
        message.to_owned(),
        None,
    );
    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// A transport-level JSON-RPC error response, carrying the request's own id.
///
/// SEP-2575 requires every error response to echo the id, and a rejection the
/// client cannot correlate is one it cannot act on — with several requests in
/// flight it can't even tell which one failed. `None` is reserved for the
/// cases where there genuinely is no id to echo: an unparseable body, or a
/// check that runs before the body is read.
pub(super) fn transport_error(
    status: StatusCode,
    id: Option<&RequestId>,
    code: i32,
    message: String,
    data: Option<serde_json::Value>,
) -> Response {
    // Every refusal passes here, so this is where they become visible: a
    // DNS-rebinding probe, a misconfigured proxy, a flood.
    tracing::debug!(status = status.as_u16(), code, %message, "refused");
    let mut error = serde_json::json!({ "code": code, "message": message });
    if let (Some(obj), Some(data)) = (error.as_object_mut(), data) {
        obj.insert("data".into(), data);
    }
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    });
    (status, Json(body)).into_response()
}

/// `400` + a `HeaderMismatch` JSON-RPC error: an HTTP header did not match the
/// corresponding request-body value, or a required header is missing or
/// malformed (transports spec §Server Validation).
pub(super) fn header_mismatch_rejection(id: Option<&RequestId>, detail: &str) -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        id,
        turbomcp_core::codes::HEADER_MISMATCH,
        format!("header mismatch: {detail}"),
        None,
    )
}

/// `400` + Invalid Request (`-32600`) for an `Mcp-Session-Id` that can't name
/// a session: given twice, or not visible ASCII. The header is the `2025-*`
/// wires', which have no header-mismatch code.
pub(super) fn session_header_rejection(detail: &str) -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        None,
        turbomcp_core::codes::INVALID_REQUEST,
        format!("Invalid Request: {detail}"),
        None,
    )
}

/// `401` for a stream opened on a token already past its `exp`, with the
/// authenticator's challenge for it (a bare `invalid_token` one without).
pub(super) fn lapsed_token_rejection(
    authenticator: Option<&dyn turbomcp_service::HttpAuthenticator>,
) -> Response {
    let challenge = authenticator
        .and_then(turbomcp_service::HttpAuthenticator::expired_token)
        .unwrap_or_else(|| {
            r#"Bearer error="invalid_token", error_description="the token has expired""#.to_owned()
        });
    challenge_response(401, &challenge)
}

/// `400` + `-32600` for a request with more than one `Host` line (RFC 9112
/// §3.2).
pub(super) fn repeated_host_rejection() -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        None,
        turbomcp_core::codes::INVALID_REQUEST,
        "Invalid Request: more than one Host header".to_owned(),
        None,
    )
}

/// `400` + `-32602` for a stateless request whose `_meta` envelope is missing
/// a field SEP-2575 requires.
pub(super) fn envelope_rejection(id: &RequestId, field: &str) -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        Some(id),
        turbomcp_core::codes::INVALID_PARAMS,
        format!("request `_meta` is missing the required field `{field}`"),
        Some(serde_json::json!({ "missingField": field })),
    )
}

/// `400` for an explicit but unsupported `MCP-Protocol-Version` header
/// (`UnsupportedProtocolVersionError`, with the spec-required
/// `data: { supported, requested }`).
pub(super) fn version_header_rejection(
    id: Option<&RequestId>,
    requested: &str,
    serves: &[ProtocolVersion],
) -> Response {
    let supported: Vec<&str> = serves.iter().map(ProtocolVersion::as_str).collect();
    transport_error(
        StatusCode::BAD_REQUEST,
        id,
        turbomcp_core::codes::UNSUPPORTED_PROTOCOL_VERSION,
        format!("unsupported protocol version: {requested}"),
        Some(serde_json::json!({ "supported": supported, "requested": requested })),
    )
}

/// `400` for a message on the session (pre-2026-07-28) path without an
/// `Mcp-Session-Id`: "Servers that require a session ID SHOULD respond to
/// requests without an `MCP-Session-Id` header (other than initialization)
/// with HTTP 400 Bad Request."
pub(super) fn session_required_rejection(id: Option<&RequestId>) -> Response {
    transport_error(
        StatusCode::BAD_REQUEST,
        id,
        turbomcp_core::codes::NO_ACTIVE_SESSION,
        "missing Mcp-Session-Id: initialize a session first, or send a 2026-07-28 request \
         with its MCP-Protocol-Version header"
            .to_owned(),
        None,
    )
}

/// `406` + a JSON-RPC error body for a request whose `Accept` header doesn't
/// cover the response types this endpoint produces (transports spec: POST
/// clients MUST list both `application/json` and `text/event-stream`; GET
/// clients MUST list `text/event-stream`).
pub(super) fn not_acceptable_rejection(detail: &str) -> Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": { "code": turbomcp_core::codes::SERVER_ERROR, "message": format!("not acceptable: {detail}") },
    });
    (StatusCode::NOT_ACCEPTABLE, Json(body)).into_response()
}

/// A JSON-RPC response POSTed on `2026-07-28`, where a client sends none.
pub(super) fn response_on_stateless_wire_rejection() -> Response {
    let body = JsonRpcResponse::error_without_id(turbomcp_core::JsonRpcError {
        code: turbomcp_core::codes::INVALID_REQUEST,
        message: "a 2026-07-28 client sends no JSON-RPC responses: input is answered by \
                  retrying the request with inputResponses"
            .into(),
        data: None,
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// A POST whose `Content-Type` isn't `application/json`: `415`.
pub(super) fn unsupported_media_type_rejection() -> Response {
    let body = JsonRpcResponse::error_without_id(turbomcp_core::JsonRpcError {
        code: turbomcp_core::codes::INVALID_REQUEST,
        message: "POST bodies are JSON-RPC messages, sent as Content-Type: application/json".into(),
        data: None,
    });
    (StatusCode::UNSUPPORTED_MEDIA_TYPE, Json(body)).into_response()
}

/// A body that couldn't be read (over the size limit, or cut off), with an
/// HTTP status and a JSON-RPC error rather than plain text.
pub(super) fn body_read_rejection(err: &axum::Error) -> Response {
    // `to_bytes` reports a body over `max_body_bytes` as an
    // `http_body_util::LengthLimitError`, boxed in an `axum::Error` or two.
    let too_large =
        core::iter::successors(Some(err as &(dyn std::error::Error + 'static)), |cause| {
            cause.source()
        })
        .any(|cause| cause.is::<http_body_util::LengthLimitError>());
    let (status, message) = if too_large {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds this server's size limit".into(),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            format!("request body could not be read: {err}"),
        )
    };
    let body = JsonRpcResponse::error_without_id(turbomcp_core::JsonRpcError {
        code: turbomcp_core::codes::INVALID_REQUEST,
        message,
        data: None,
    });
    (status, Json(body)).into_response()
}

/// A body that isn't a valid message: `400` with the JSON-RPC error it is owed
/// (Parse error, or Invalid Request echoing the id when one was readable).
/// "The HTTP response body MAY comprise a JSON-RPC error response that has no
/// `id`", which covers a broken POSTed response too.
pub(super) fn invalid_frame_response(bad: &InvalidFrame) -> Response {
    let body = bad
        .response()
        .unwrap_or_else(|| JsonRpcResponse::error_without_id(bad.error()));
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Render a [`ProtocolError`] as a client-safe [`JsonRpcError`], redacting
/// internal transport/backend details (hostnames, connection strings) while
/// logging the full error for operators. Shared by plain-JSON and SSE paths.
pub(super) fn redacted_protocol_error(err: &ProtocolError) -> turbomcp_core::JsonRpcError {
    let mut error = err.to_jsonrpc_error();
    let generic = match err {
        ProtocolError::Transport(_) => Some("transport error"),
        ProtocolError::Unavailable(_) => Some("service temporarily unavailable"),
        ProtocolError::Internal(_) => Some("internal error"),
        _ => None,
    };
    if let Some(generic) = generic {
        tracing::warn!(error = %err, "answered with a transport-level error");
        error.message = generic.to_owned();
    }
    error
}

/// Map a service/transport [`ProtocolError`] to an HTTP status + JSON-RPC error
/// body. User `McpError`s never reach here — the dispatcher renders
/// them as `Ok` error *responses*; this is for parse/version/shutdown conditions.
/// The request's id is echoed whenever the caller has it: a multiplexing
/// client can't correlate an error that doesn't name its request.
pub(super) fn protocol_error_response(err: &ProtocolError, id: Option<RequestId>) -> Response {
    let status = match err {
        ProtocolError::Parse(_) => StatusCode::BAD_REQUEST,
        // Spec §Session Management: an expired/unknown session answers 404 so
        // the client starts over with a fresh initialize.
        ProtocolError::UnknownSession(_) => StatusCode::NOT_FOUND,
        ProtocolError::Transport(_)
        | ProtocolError::ServerShuttingDown
        | ProtocolError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        ProtocolError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let error = redacted_protocol_error(err);
    let body = match id {
        Some(id) => JsonRpcResponse::error(id, error),
        None => JsonRpcResponse::error_without_id(error),
    };
    let mut response = (status, Json(body)).into_response();
    if matches!(
        err,
        ProtocolError::Unavailable(_) | ProtocolError::RateLimited(_)
    ) {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backend_failure_reaches_the_client_without_its_details() {
        let response = protocol_error_response(
            &ProtocolError::Unavailable("redis://admin:pw@10.0.0.5 refused".into()),
            None,
        );
        let body =
            futures::executor::block_on(axum::body::to_bytes(response.into_body(), 4096)).unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("redis"), "{text}");
        assert!(text.contains("temporarily unavailable"), "{text}");
    }

    /// A body over the limit is told apart by its error's type, whatever
    /// the error says.
    #[test]
    fn only_a_body_over_the_limit_is_413() {
        let over = futures::executor::block_on(axum::body::to_bytes(
            axum::body::Body::from("longer than one byte"),
            1,
        ))
        .unwrap_err();
        assert_eq!(
            body_read_rejection(&over).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let cut_off = axum::Error::new(std::io::Error::other(
            "stream reset by peer past its length limit",
        ));
        assert_eq!(
            body_read_rejection(&cut_off).status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_rate_limited_refusal_is_429_with_retry_after() {
        let response = protocol_error_response(&ProtocolError::RateLimited("quota".into()), None);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(header::RETRY_AFTER));

        let response = protocol_error_response(&ProtocolError::Unavailable("down".into()), None);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }
}
