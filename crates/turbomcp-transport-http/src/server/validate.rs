//! Request-metadata header validation (transports spec §Server Validation).

use axum::http::HeaderMap;
use axum::response::Response;
use turbomcp_core::{JsonRpcMessage, ProtocolVersion, RequestId, meta};
use turbomcp_service::spi::mcp_headers;

use super::reject::header_mismatch_rejection;
use crate::headers;

/// The id this message owes a response to — `None` for anything but a request.
/// Captured before dispatch so a panicking handler can still be answered (see
/// [`catch_handler_panic`]).
pub(super) fn request_id(msg: &JsonRpcMessage) -> Option<RequestId> {
    match msg {
        JsonRpcMessage::Request(r) => Some(r.id.clone()),
        _ => None,
    }
}

/// The protocol version a message's own `_meta` declares, if any — the
/// stateless draft envelope. Must be read **before** the dual-stack routing
/// stamps a session's negotiated version into version-less legacy bodies.
pub(super) fn declared_version(msg: &JsonRpcMessage) -> Option<&str> {
    let params = match msg {
        JsonRpcMessage::Request(r) => r.params.as_ref(),
        JsonRpcMessage::Notification(n) => n.params.as_ref(),
        JsonRpcMessage::Response(_) => None,
    }?;
    params
        .get("_meta")?
        .get(meta::keys::PROTOCOL_VERSION)?
        .as_str()
}

/// The request's `MCP-Protocol-Version`, if it sent one. `Err` (with what to
/// report as the requested version) for a value that isn't visible ASCII or
/// a header sent more than once: "invalid" is answered `400`, not read as
/// absent, and two values are two answers to which revision this is.
pub(super) fn version_header(headers: &HeaderMap) -> Result<Option<&str>, &'static str> {
    let mut sent = headers.get_all(&headers::PROTOCOL_VERSION).iter();
    let Some(first) = sent.next() else {
        return Ok(None);
    };
    if sent.next().is_some() {
        return Err("<repeated>");
    }
    first.to_str().map(Some).map_err(|_| "<invalid>")
}

/// Whether `name` was sent more than once.
fn repeated(headers: &HeaderMap, name: &axum::http::HeaderName) -> bool {
    headers.get_all(name).iter().nth(1).is_some()
}

/// Reject duplicate singleton MCP transport headers unconditionally across
/// `POST`, `GET`, and `DELETE`, regardless of protocol wire or event-store
/// configuration. Two copies of any of these headers let a proxy and this
/// server route or resume on different values.
pub(super) fn reject_duplicate_singleton_headers(
    headers: &HeaderMap,
    id: Option<&RequestId>,
) -> Option<Response> {
    for (name, label) in [
        (&headers::PROTOCOL_VERSION, "MCP-Protocol-Version"),
        (&headers::SESSION_ID, "Mcp-Session-Id"),
        (&headers::LAST_EVENT_ID, "Last-Event-ID"),
    ] {
        if repeated(headers, name) {
            return Some(header_mismatch_rejection(
                id,
                &format!("{label} header sent more than once"),
            ));
        }
    }
    None
}

/// Validate an optional `Mcp-Method` header against `expected_method`.
/// Absence is allowed; duplicate, non-ASCII, or contradicting values are
/// rejected with `400` + `HEADER_MISMATCH`.
fn check_optional_method_header(
    headers: &HeaderMap,
    expected_method: &str,
    id: Option<&RequestId>,
) -> Option<Response> {
    let mut sent = headers.get_all(&headers::MCP_METHOD).iter();
    let first = sent.next()?;
    if sent.next().is_some() {
        return Some(header_mismatch_rejection(
            id,
            "mcp-method header sent more than once",
        ));
    }
    let Ok(method) = first.to_str() else {
        return Some(header_mismatch_rejection(
            id,
            "Mcp-Method header is not valid ASCII",
        ));
    };
    if method != expected_method {
        return Some(header_mismatch_rejection(
            id,
            &format!(
                "Mcp-Method header ({method}) does not match the request body ({expected_method})"
            ),
        ));
    }
    None
}

/// Validate the transport's request-metadata headers against the body
/// (transports spec §Request Metadata / §Server Validation). Applies to
/// messages whose body `_meta` declares a protocol version — the stateless
/// draft envelope — and also guards `initialize` and notifications against
/// contradicting or duplicate routing headers. Any failure is `400` + a
/// `HeaderMismatch` JSON-RPC error.
///
/// Headers are pure **mirrors** — the body stays authoritative and values are
/// never sourced *from* headers (the earlier fill-absent `Mcp-Param-*` merge
/// is gone; it let a header inject an argument the body omitted).
pub(super) fn validate_request_headers(
    msg: &JsonRpcMessage,
    headers: &HeaderMap,
) -> Option<Response> {
    let declared = declared_version(msg);
    // Every rejection below echoes this, so the client can correlate it.
    let id = match msg {
        JsonRpcMessage::Request(r) => Some(&r.id),
        _ => None,
    };
    // A malformed or repeated version header was refused before this point.
    let header_version = version_header(headers).ok().flatten();

    // The mirror invariant: when both the header and the body name a version,
    // they MUST agree — whatever the versions.
    if let (Some(h), Some(d)) = (header_version, declared)
        && h != d
    {
        return Some(header_mismatch_rejection(
            id,
            &format!("MCP-Protocol-Version header ({h}) does not match the request body ({d})"),
        ));
    }

    let declared_draft =
        declared.is_some_and(|d| ProtocolVersion::from_wire(d) == ProtocolVersion::V2026_07_28);
    let header_draft = header_version
        .is_some_and(|h| ProtocolVersion::from_wire(h) == ProtocolVersion::V2026_07_28);

    // An intermediary that routes on one copy of a repeated header while
    // this server validates the other is the split the mirrors exist to
    // prevent. Always enforce uniqueness when the draft protocol is declared
    // in either the header or the body, regardless of message kind.
    if declared_draft || header_draft {
        let mirrors = headers
            .keys()
            .filter(|name| name.as_str().starts_with(headers::MCP_PARAM_PREFIX));
        for name in [&headers::MCP_METHOD, &headers::MCP_NAME]
            .into_iter()
            .chain(mirrors)
        {
            if repeated(headers, name) {
                return Some(header_mismatch_rejection(
                    id,
                    &format!("{name} header sent more than once"),
                ));
            }
        }
    }

    // `initialize` carries no `_meta.protocolVersion` envelope on legacy wires,
    // but an explicitly supplied `MCP-Protocol-Version` must still agree with
    // `params.protocolVersion`, and an explicitly supplied `Mcp-Method` must
    // equal `"initialize"`.
    if let JsonRpcMessage::Request(r) = msg
        && r.method == "initialize"
    {
        if let (Some(h), Some(body_v)) = (
            header_version,
            r.params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(serde_json::Value::as_str),
        ) && h != body_v
        {
            return Some(header_mismatch_rejection(
                id,
                &format!(
                    "MCP-Protocol-Version header ({h}) does not match initialize protocolVersion ({body_v})"
                ),
            ));
        }
        if let Some(rej) = check_optional_method_header(headers, &r.method, id) {
            return Some(rej);
        }
        if (declared_draft || header_draft) && headers.contains_key(&headers::MCP_NAME) {
            return Some(header_mismatch_rejection(
                id,
                "unexpected Mcp-Name header for method `initialize`",
            ));
        }
        return None;
    }

    // Notifications do not require `Mcp-Method`, but a supplied `Mcp-Method`
    // must be single, valid ASCII, and equal to the notification's `method`.
    if let JsonRpcMessage::Notification(n) = msg {
        if declared_draft && header_version.is_none() {
            return Some(header_mismatch_rejection(
                None,
                "missing required MCP-Protocol-Version header",
            ));
        }
        return check_optional_method_header(headers, &n.method, None);
    }

    // The remaining rules apply to draft-enveloped requests.
    if !declared_draft {
        return None;
    }
    if header_version.is_none() {
        // The draft requires the version header on every POST; this server
        // supports no pre-2025-06-18 clients, so absence is a rejection.
        return Some(header_mismatch_rejection(
            id,
            "missing required MCP-Protocol-Version header",
        ));
    }
    let JsonRpcMessage::Request(req) = msg else {
        return None;
    };

    // `Mcp-Method` is required on every draft request POST and mirrors `method`.
    match headers.get(&headers::MCP_METHOD) {
        None => {
            return Some(header_mismatch_rejection(
                id,
                "missing required Mcp-Method header",
            ));
        }
        Some(raw) => match raw.to_str() {
            Err(_) => {
                return Some(header_mismatch_rejection(
                    id,
                    "Mcp-Method header is not valid ASCII",
                ));
            }
            Ok(m) if m != req.method => {
                return Some(header_mismatch_rejection(
                    id,
                    &format!(
                        "Mcp-Method header ({m}) does not match the request body ({})",
                        req.method
                    ),
                ));
            }
            Ok(_) => {}
        },
    }

    // `Mcp-Name` is required for `tools/call`/`resources/read`/`prompts/get`
    // and mirrors `params.name`/`params.uri` (Base64 sentinel decoded). On the
    // Tasks extension's methods it mirrors `params.taskId`; the core spec
    // doesn't require it there, so it is checked only when sent. For any other
    // method, an unsolicited `Mcp-Name` header is refused so a caller cannot
    // spoof routing metadata to intermediaries.
    if let Some(field) = mcp_headers::routing_name_field(&req.method) {
        let required = mcp_headers::name_field_for(&req.method).is_some();
        let body_value = req
            .params
            .as_ref()
            .and_then(|p| p.get(field))
            .and_then(serde_json::Value::as_str);
        let sent = headers.get(&headers::MCP_NAME);
        if sent.is_none() && !required {
            return None;
        }
        let Some(raw) = sent else {
            return Some(header_mismatch_rejection(
                id,
                "missing required Mcp-Name header",
            ));
        };
        let Ok(raw) = raw.to_str() else {
            return Some(header_mismatch_rejection(
                id,
                "Mcp-Name header is not valid ASCII",
            ));
        };
        let Some(decoded) = mcp_headers::decode_value(raw) else {
            return Some(header_mismatch_rejection(
                id,
                "malformed Base64 sentinel in Mcp-Name header",
            ));
        };
        if body_value != Some(decoded.as_str()) {
            return Some(header_mismatch_rejection(
                id,
                &format!("Mcp-Name header does not match the request body's `{field}`"),
            ));
        }
    } else if headers.contains_key(&headers::MCP_NAME) {
        return Some(header_mismatch_rejection(
            id,
            &format!("unexpected Mcp-Name header for method `{}`", req.method),
        ));
    }

    // `Mcp-Param-*` values are checked by the dispatcher, which knows the
    // tool's schema and so which argument each header actually mirrors (see
    // the observed-header hand-off in the endpoint).

    None
}

/// Whether the message's `params._meta` already states a protocol version (a
/// modern stateless request does; a legacy post-initialize request doesn't).
pub(super) fn message_has_version(msg: &JsonRpcMessage) -> bool {
    let params = match msg {
        JsonRpcMessage::Request(r) => r.params.as_ref(),
        JsonRpcMessage::Notification(n) => n.params.as_ref(),
        JsonRpcMessage::Response(_) => None,
    };
    params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(meta::keys::PROTOCOL_VERSION))
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};
    use serde_json::json;
    use turbomcp_core::JsonRpcRequest;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    /// A draft-enveloped `tools/call` body and its compliant header set.
    fn draft_call(region: &str) -> JsonRpcMessage {
        JsonRpcMessage::Request(JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": "locate",
                "arguments": { "region": region, "n": 3, "ok": true },
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
            })),
        ))
    }

    fn draft_call_headers<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut all = vec![
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "locate"),
        ];
        all.extend_from_slice(extra);
        all
    }

    /// On `tasks/*`, `Mcp-Name` is the task id: optional for the server, but
    /// when a client sends one it has to be right, or a load balancer routed
    /// the poll by a different task than the body names.
    #[test]
    fn a_task_poll_mcp_name_is_checked_when_present() {
        let poll = JsonRpcMessage::Request(JsonRpcRequest::new(
            1,
            "tasks/get",
            Some(json!({
                "taskId": "t-1",
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
            })),
        ));
        let base = [
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tasks/get"),
        ];
        assert!(validate_request_headers(&poll, &headers(&base)).is_none());
        let mut named = base.to_vec();
        named.push(("Mcp-Name", "t-1"));
        assert!(validate_request_headers(&poll, &headers(&named)).is_none());
        let mut wrong = base.to_vec();
        wrong.push(("Mcp-Name", "t-2"));
        assert!(validate_request_headers(&poll, &headers(&wrong)).is_some());
    }

    #[test]
    fn a_malformed_or_repeated_version_header_is_not_absent() {
        assert_eq!(version_header(&HeaderMap::new()), Ok(None));
        assert_eq!(
            version_header(&headers(&[("mcp-protocol-version", "2025-11-25")])),
            Ok(Some("2025-11-25"))
        );
        let mut bad = HeaderMap::new();
        bad.insert(
            &headers::PROTOCOL_VERSION,
            HeaderValue::from_bytes(b"2025-11-25\xff").unwrap(),
        );
        assert_eq!(version_header(&bad), Err("<invalid>"));
        let mut twice = headers(&[("mcp-protocol-version", "2025-11-25")]);
        twice.append(
            &headers::PROTOCOL_VERSION,
            HeaderValue::from_static("2026-07-28"),
        );
        assert_eq!(version_header(&twice), Err("<repeated>"));
    }

    #[test]
    fn a_repeated_routing_header_is_refused() {
        let msg = draft_call("eu");
        let mut h = headers(&draft_call_headers(&[]));
        h.append(&headers::MCP_METHOD, HeaderValue::from_static("tools/list"));
        assert!(validate_request_headers(&msg, &h).is_some());
    }

    /// A gateway routing on the first `Mcp-Param-Region` while the server
    /// checks the second would see a value nobody validated.
    #[test]
    fn a_repeated_mirror_header_is_refused() {
        let msg = draft_call("eu");
        let mut h = headers(&draft_call_headers(&[("Mcp-Param-region", "eu")]));
        assert!(validate_request_headers(&msg, &h).is_none());
        h.append("mcp-param-region", HeaderValue::from_static("us"));
        assert!(validate_request_headers(&msg, &h).is_some());
    }

    #[test]
    fn validation_passes_a_compliant_draft_request() {
        let msg = draft_call("us-west");
        let ok = validate_request_headers(
            &msg,
            &headers(&draft_call_headers(&[
                ("Mcp-Param-region", "us-west"),
                ("Mcp-Param-n", "3"),
                ("Mcp-Param-ok", "true"),
            ])),
        );
        assert!(ok.is_none());
    }

    #[test]
    fn validation_skips_bodies_without_a_declared_version() {
        // Legacy traffic (no `_meta` version envelope) keeps the session
        // flow's tolerance — no headers required here.
        let msg = JsonRpcMessage::Request(JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "locate", "arguments": {} })),
        ));
        assert!(validate_request_headers(&msg, &headers(&[])).is_none());
    }

    #[test]
    fn validation_requires_and_matches_the_standard_headers() {
        let msg = draft_call("us-west");
        // Missing version header.
        assert!(validate_request_headers(&msg, &headers(&[])).is_some());
        // Version header not matching the body.
        assert!(
            validate_request_headers(
                &msg,
                &headers(&[
                    ("MCP-Protocol-Version", "2025-11-25"),
                    ("Mcp-Method", "tools/call"),
                    ("Mcp-Name", "locate"),
                ])
            )
            .is_some()
        );
        // Missing Mcp-Method.
        assert!(
            validate_request_headers(
                &msg,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Name", "locate")
                ])
            )
            .is_some()
        );
        // Mcp-Name not matching `params.name`.
        assert!(
            validate_request_headers(
                &msg,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/call"),
                    ("Mcp-Name", "other_tool"),
                ])
            )
            .is_some()
        );
    }

    #[test]
    fn notifications_allow_absent_method_but_reject_forged_duplicate_or_non_ascii() {
        use turbomcp_core::JsonRpcNotification;

        let note = JsonRpcMessage::Notification(JsonRpcNotification::new(
            "notifications/cancelled",
            Some(json!({ "requestId": 1 })),
        ));
        // Absent Mcp-Method is permitted (both with and without draft version header).
        assert!(validate_request_headers(&note, &headers(&[])).is_none());
        assert!(
            validate_request_headers(&note, &headers(&[("MCP-Protocol-Version", "2026-07-28")]))
                .is_none()
        );
        // Matching Mcp-Method is permitted.
        assert!(
            validate_request_headers(
                &note,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "notifications/cancelled"),
                ])
            )
            .is_none()
        );
        // Contradicting Mcp-Method is rejected (header-body smuggling).
        assert!(
            validate_request_headers(
                &note,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/call"),
                ])
            )
            .is_some()
        );
        // Duplicate Mcp-Method / Mcp-Name / Mcp-Param-* under draft header is rejected.
        let mut dup = headers(&[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "notifications/cancelled"),
        ]);
        dup.append(&headers::MCP_METHOD, HeaderValue::from_static("tools/call"));
        assert!(validate_request_headers(&note, &dup).is_some());

        let mut dup_param = headers(&[("MCP-Protocol-Version", "2026-07-28")]);
        dup_param.append("mcp-param-tenant", HeaderValue::from_static("a"));
        dup_param.append("mcp-param-tenant", HeaderValue::from_static("b"));
        assert!(validate_request_headers(&note, &dup_param).is_some());

        // Non-ASCII Mcp-Method is rejected.
        let mut non_ascii = headers(&[("MCP-Protocol-Version", "2026-07-28")]);
        non_ascii.insert(
            &headers::MCP_METHOD,
            HeaderValue::from_bytes(b"notifications/\xff").unwrap(),
        );
        assert!(validate_request_headers(&note, &non_ascii).is_some());
    }

    #[test]
    fn initialize_checks_optional_version_and_method_headers() {
        let init = JsonRpcMessage::Request(JsonRpcRequest::new(
            1,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            })),
        ));
        assert!(validate_request_headers(&init, &headers(&[])).is_none());
        assert!(
            validate_request_headers(
                &init,
                &headers(&[
                    ("MCP-Protocol-Version", "2025-11-25"),
                    ("Mcp-Method", "initialize"),
                ])
            )
            .is_none()
        );
        // Contradicting MCP-Protocol-Version header.
        assert!(
            validate_request_headers(&init, &headers(&[("MCP-Protocol-Version", "2025-06-18")]))
                .is_some()
        );
        // Contradicting Mcp-Method header.
        assert!(
            validate_request_headers(&init, &headers(&[("Mcp-Method", "tools/call")])).is_some()
        );
    }

    #[test]
    fn unsolicited_mcp_name_on_non_named_draft_request_is_rejected() {
        let list = JsonRpcMessage::Request(JsonRpcRequest::new(
            1,
            "tools/list",
            Some(json!({
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
            })),
        ));
        assert!(
            validate_request_headers(
                &list,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/list"),
                ])
            )
            .is_none()
        );
        assert!(
            validate_request_headers(
                &list,
                &headers(&[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/list"),
                    ("Mcp-Name", "admin_tool"),
                ])
            )
            .is_some()
        );
    }
}
