//! `_meta` well-known keys and propagation policy.
//!
//! The framework consumes a fixed set of keys; everything else is preserved in
//! [`crate::RequestContext::propagated_meta`] and echoed back on responses.
//! Extensions add keys under their reverse-DNS namespace.
//!
//! [`keys`] is public API. The helper functions are shared by the TurboMCP
//! crates and hidden: they can change in any release.

use crate::{JsonRpcMessage, ProtocolVersion, TraceContext};
use alloc::string::{String, ToString};
use serde_json::{Map, Value};

/// Well-known `_meta` keys recognized by the framework.
pub mod keys {
    /// Per-request protocol version (`2026-07-28` stateless model).
    pub const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
    /// Progress correlation token.
    pub const PROGRESS_TOKEN: &str = "progressToken";
    /// W3C Trace Context — `traceparent`.
    pub const TRACEPARENT: &str = "traceparent";
    /// W3C Trace Context — `tracestate`.
    pub const TRACESTATE: &str = "tracestate";
    /// W3C Baggage.
    pub const BAGGAGE: &str = "baggage";
    /// Subscription stream correlation id (`2026-07-28` `subscriptions/listen`).
    pub const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
    /// Per-request client implementation info (`2026-07-28` stateless model).
    pub const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
    /// Server implementation info, carried in a *result's* `_meta` (the
    /// `2026-07-28` stateless model, where there is no `initialize` result to
    /// put it in). The 2026-07-28 RC had briefly promoted it back to a
    /// first-class `DiscoverResult.serverInfo`; the frozen spec reverted that,
    /// so identity travels here on every result a server chooses to sign.
    pub const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
    /// Per-request client capabilities (draft stateless model). Gates which
    /// MRTR input requests a server may send (SEP-2322 MUST).
    pub const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
    /// Per-request log-level opt-in (draft; replaces `logging/setLevel`).
    /// Absent ⇒ the server MUST NOT send `notifications/message` for the
    /// request.
    pub const LOG_LEVEL: &str = "io.modelcontextprotocol/logLevel";
    /// The task a message belongs to (`2025-11-25` Tasks): an object with a
    /// `taskId`, on every request, notification and response related to a
    /// task other than the `tasks/*` operations themselves.
    pub const RELATED_TASK: &str = "io.modelcontextprotocol/related-task";

    /// Tags categorizing a *component* (a tool, resource, resource template, or
    /// prompt) — an array of strings in that component's own `_meta`, not a
    /// request key like the rest of this module. Written by
    /// `#[tool(tags(…))]` and read back by catalog policy.
    ///
    /// Namespaced deliberately. The spec's `_meta` rules make a prefix optional,
    /// but unprefixed names are where the schema reserves purpose-specific
    /// metadata, so a bare `tags` would be squatting on a name MCP may define.
    /// `io.turbomcp` is a legal prefix: the reservation covers prefixes whose
    /// second label is `modelcontextprotocol` or `mcp`.
    pub const TAGS: &str = "io.turbomcp/tags";

    /// The OAuth scopes a *component* requires, as an array of strings in its
    /// own `_meta` — what `#[tool(scopes(…))]` declares.
    ///
    /// On the wire because that is the only place a catalog policy can read it
    /// from: the requirement has to be visible at `tools/list` time to filter
    /// the list, and a component contributed by a mounted server carries its
    /// own (a proxied one, when the gateway enforces its upstream's scopes).
    /// It discloses nothing new — a caller learns the same requirement by
    /// calling and reading the refusal.
    pub const SCOPES: &str = "io.turbomcp/scopes";

    /// What kind of failure a tool error result reports: the
    /// [`McpErrorKind::name`](crate::McpErrorKind::name) of the error its
    /// handler returned (`invalid_params`, `resource_not_found`, …), in the
    /// *result's* `_meta`.
    ///
    /// A tool that fails answers `isError: true` with the message as text,
    /// because that is the channel the model reads. The text alone would
    /// erase the classification, so it travels here, where the spec puts
    /// data for the client rather than the model.
    pub const ERROR_KIND: &str = "io.turbomcp/errorKind";

    /// The `data` a tool error carried, in the *result's* `_meta` beside
    /// [`ERROR_KIND`]: what the error would have sent as a JSON-RPC error's
    /// `data` ([`McpError::jsonrpc_data`](crate::McpError::jsonrpc_data)).
    /// Absent when there is none.
    pub const ERROR_DATA: &str = "io.turbomcp/errorData";
}

#[doc(hidden)]
/// The first required `_meta` field a `2026-07-28` request is missing, or
/// `None` if the envelope is complete.
///
/// SEP-2575 made the stateless model's `RequestMetaObject` carry the facts the
/// `initialize` handshake used to establish, and the schema marks both
/// `protocolVersion` and `clientCapabilities` **required** (`clientInfo` is
/// only a SHOULD). A request missing either is malformed — invalid params —
/// not a version-negotiation failure.
///
/// One definition, because two layers act on it: the dispatcher rejects the
/// request, and the HTTP transport additionally answers `400` rather than the
/// usual `200`-plus-error-body. Applies only to the stateless wire — earlier
/// revisions establish these at `initialize` and carry no request envelope.
#[must_use]
pub fn missing_request_envelope_field(params: Option<&Value>) -> Option<&'static str> {
    let meta = params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object);
    let Some(meta) = meta else {
        // No `_meta` at all: report the version, the field a client is most
        // likely to have forgotten and the one that identifies the wire.
        return Some(keys::PROTOCOL_VERSION);
    };
    // Present and of the type the schema requires: a `null` or a string
    // where an object belongs is as absent as a missing key.
    if !meta
        .get(keys::PROTOCOL_VERSION)
        .is_some_and(Value::is_string)
    {
        return Some(keys::PROTOCOL_VERSION);
    }
    if !meta
        .get(keys::CLIENT_CAPABILITIES)
        .is_some_and(Value::is_object)
    {
        return Some(keys::CLIENT_CAPABILITIES);
    }
    None
}

/// Whether a `_meta` key is consumed by the framework (and therefore should not
/// be blindly propagated to responses without the framework's involvement).
#[must_use]
pub(crate) fn is_framework_key(key: &str) -> bool {
    matches!(
        key,
        keys::PROTOCOL_VERSION
            | keys::PROGRESS_TOKEN
            | keys::TRACEPARENT
            | keys::TRACESTATE
            | keys::BAGGAGE
            | keys::SUBSCRIPTION_ID
            | keys::CLIENT_INFO
            | keys::SERVER_INFO
            | keys::CLIENT_CAPABILITIES
            | keys::LOG_LEVEL
            | keys::RELATED_TASK
    )
}

#[doc(hidden)]
/// Whether `key` is a `_meta` key with a prefix, by the spec's naming rules:
/// a prefix of dot-separated labels (each starting with a letter, ending with
/// a letter or digit, hyphens inside) and a slash, then a non-empty name that
/// begins and ends alphanumeric with `-`, `_` or `.` inside. Extension
/// identifiers "MUST follow the `_meta` key naming rules, with a mandatory
/// prefix" (`io.modelcontextprotocol/tasks`, `com.example/ui`).
#[must_use]
pub fn is_prefixed_key(key: &str) -> bool {
    let Some((prefix, name)) = key.split_once('/') else {
        return false;
    };
    let label = |l: &str| {
        let bytes = l.as_bytes();
        matches!(bytes.first(), Some(b) if b.is_ascii_alphabetic())
            && matches!(bytes.last(), Some(b) if b.is_ascii_alphanumeric())
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    };
    let name_ok = {
        let bytes = name.as_bytes();
        matches!(bytes.first(), Some(b) if b.is_ascii_alphanumeric())
            && matches!(bytes.last(), Some(b) if b.is_ascii_alphanumeric())
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    !prefix.is_empty() && prefix.split('.').all(label) && name_ok
}

/// Extract the per-request protocol version from a `_meta` map (draft model).
///
/// Returns `None` if the key is absent or not a string. Unrecognized version
/// strings parse to [`ProtocolVersion::Unknown`] rather than `None`.
#[must_use]
pub(crate) fn extract_protocol_version(meta: &Map<String, Value>) -> Option<ProtocolVersion> {
    meta.get(keys::PROTOCOL_VERSION)
        .and_then(Value::as_str)
        .map(ProtocolVersion::from_wire)
}

/// Whether `key` uses an MCP-reserved prefix under the `_meta` naming rules:
/// `(label.)*(modelcontextprotocol|mcp).label/` (e.g. `io.modelcontextprotocol/`,
/// `modelcontextprotocol.io/`, `api.mcp.org/`).
#[must_use]
pub fn is_reserved_mcp_prefix(key: &str) -> bool {
    let Some((prefix, _)) = key.split_once('/') else {
        return false;
    };
    // Reverse-DNS form: `io.modelcontextprotocol/...`, `org.mcp/...`,
    // `com.modelcontextprotocol.sub/...` (second label is `modelcontextprotocol`
    // or `mcp`), OR domain form: `modelcontextprotocol.io/...`,
    // `sub.mcp.io/...` (penultimate label is `modelcontextprotocol` or `mcp`).
    let is_mcp_label =
        |s: &str| s.eq_ignore_ascii_case("modelcontextprotocol") || s.eq_ignore_ascii_case("mcp");
    let mut labels = prefix.split('.');
    let Some(first) = labels.next() else {
        return false;
    };
    let Some(second) = labels.next() else {
        return false;
    };
    if is_mcp_label(second) {
        return true;
    }
    let mut penultimate = first;
    let mut last = second;
    for label in labels {
        penultimate = last;
        last = label;
    }
    is_mcp_label(penultimate)
}

/// Partition a `_meta` map into (framework-consumed, propagated) halves.
///
/// The propagated half is what the framework preserves on the request context
/// and echoes to response `_meta` unless a handler overrides it.
#[must_use]
pub fn partition(meta: Map<String, Value>) -> (Map<String, Value>, Map<String, Value>) {
    let mut consumed = Map::new();
    let mut propagated = Map::new();
    for (k, v) in meta {
        if is_framework_key(&k) {
            consumed.insert(k, v);
        } else {
            propagated.insert(k, v);
        }
    }
    (consumed, propagated)
}

#[doc(hidden)]
/// Insert `key: value` into a request's or notification's `params._meta`,
/// creating `params` and `_meta` as needed. Responses are left untouched, as
/// are (already-invalid) non-object `params`.
///
/// The session adapter uses it to stamp a legacy session's negotiated
/// protocol version onto version-less messages; the client, to stamp its own
/// request envelope.
pub fn set_request_meta(msg: &mut JsonRpcMessage, key: &str, value: Value) {
    let params = match msg {
        JsonRpcMessage::Request(r) => &mut r.params,
        JsonRpcMessage::Notification(n) => &mut n.params,
        JsonRpcMessage::Response(_) => return,
    };
    if matches!(params, None | Some(Value::Null)) {
        *params = Some(Value::Object(Map::new()));
    }
    let Some(obj) = params.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    let meta = obj
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(key.to_string(), value);
    }
}

/// The most of a `tracestate` kept: the 512 bytes W3C Trace Context §3.3.1.5
/// requires a participant to propagate.
const MAX_TRACESTATE_BYTES: usize = 512;
/// The most of a `baggage` kept: the 8,192 bytes W3C Baggage §3.3.1 requires
/// a participant to propagate.
const MAX_BAGGAGE_BYTES: usize = 8192;
/// The most of a `traceparent` from a later version kept (version `00` is
/// exactly 55 bytes).
const MAX_TRACEPARENT_BYTES: usize = 128;

/// Whether `value` is a W3C `traceparent` (Trace Context §3.2):
/// `version-traceid-parentid-flags` in lowercase hex, a version other than
/// `ff`, and a trace id and parent id that aren't all zeros. A version after
/// `00` may append fields after a dash.
fn is_traceparent(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() < 55 || !is_header_value(value, MAX_TRACEPARENT_BYTES) {
        return false;
    }
    let hex = |s: &[u8]| s.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let nonzero = |s: &[u8]| s.iter().any(|&c| c != b'0');
    let (version, trace_id, parent_id, flags) = (&b[..2], &b[3..35], &b[36..52], &b[53..55]);
    let tail = match version {
        b"00" => b.len() == 55,
        _ => b.len() == 55 || b[55] == b'-',
    };
    b[2] == b'-'
        && b[35] == b'-'
        && b[52] == b'-'
        && hex(version)
        && hex(trace_id)
        && hex(parent_id)
        && hex(flags)
        && version != b"ff"
        && nonzero(trace_id)
        && nonzero(parent_id)
        && tail
}

/// Whether `value` may travel as a header: at most `max` bytes, and no
/// control character (a CR or LF in one would end the header line) but the
/// tab, which W3C lists allow around their commas.
fn is_header_value(value: &str, max: usize) -> bool {
    value.len() <= max && !value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

/// Extract the W3C Trace Context (`traceparent`/`tracestate`/`baggage`) from a
/// `_meta` map, if it carries a well-formed `traceparent` (SEP-414
/// propagation over `_meta`).
///
/// `traceparent` is required for a trace context to exist; `tracestate` and
/// `baggage` are optional vendor/state additions. It all comes from the
/// caller, and a handler or the gateway passes it on, so a `traceparent` that
/// isn't W3C's form, or a `tracestate` or `baggage` past W3C's sizes or with a
/// control character in it, is left out.
#[must_use]
pub fn extract_trace_context(meta: &Map<String, Value>) -> Option<TraceContext> {
    let traceparent = meta
        .get(keys::TRACEPARENT)
        .and_then(Value::as_str)
        .filter(|value| is_traceparent(value))?;
    let field = |key: &str, max: usize| {
        meta.get(key)
            .and_then(Value::as_str)
            .filter(|value| is_header_value(value, max))
            .map(ToString::to_string)
    };
    Some(TraceContext {
        traceparent: traceparent.to_string(),
        tracestate: field(keys::TRACESTATE, MAX_TRACESTATE_BYTES),
        baggage: field(keys::BAGGAGE, MAX_BAGGAGE_BYTES),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prefixed_keys_follow_the_naming_rules() {
        for good in [
            "io.modelcontextprotocol/tasks",
            "com.example/ui",
            "com.example-co.mcp/a.b_c-d",
            "x/y",
        ] {
            assert!(is_prefixed_key(good), "{good}");
        }
        for bad in [
            "tasks",
            "/tasks",
            "com.example/",
            "com..example/x",
            "1com.example/x",
            "com.example-/x",
            "com.example/-x",
            "com.example/x/y",
            "com.example/x y",
        ] {
            assert!(!is_prefixed_key(bad), "{bad}");
        }
    }

    #[test]
    fn reserved_mcp_prefix_matches_reverse_dns_and_domain_forms() {
        for reserved in [
            "io.modelcontextprotocol/foo",
            "org.mcp/foo",
            "com.modelcontextprotocol.sub/foo",
            "modelcontextprotocol.io/foo",
            "mcp.io/foo",
            "sub.mcp.io/foo",
            "a.b.MCP.io/foo",
        ] {
            assert!(is_reserved_mcp_prefix(reserved), "{reserved}");
        }
        for allowed in [
            "bare",
            "mcp/foo",
            "io.turbomcp/tags",
            "a.b.c/foo",
            "a.b.mcp/foo",
            "mcp.a.b.c/foo",
        ] {
            assert!(!is_reserved_mcp_prefix(allowed), "{allowed}");
        }
    }

    #[test]
    fn extracts_draft_version() {
        let mut meta = Map::new();
        meta.insert(keys::PROTOCOL_VERSION.into(), json!("2026-07-28"));
        assert_eq!(
            extract_protocol_version(&meta),
            Some(ProtocolVersion::V2026_07_28)
        );
    }

    #[test]
    fn partition_preserves_user_keys_only() {
        let mut meta = Map::new();
        meta.insert(keys::TRACEPARENT.into(), json!("00-abc-def-01"));
        meta.insert("com.acme/tenant".into(), json!("t-42"));
        let (consumed, propagated) = partition(meta);
        assert!(consumed.contains_key(keys::TRACEPARENT));
        assert!(propagated.contains_key("com.acme/tenant"));
        assert_eq!(propagated.len(), 1);
    }

    #[test]
    fn every_wellknown_key_is_framework_consumed() {
        // Dropping any of these from `is_framework_key` would leak it into
        // `propagated_meta` (and echo it back on responses) — pin the full set.
        let framework = [
            keys::PROTOCOL_VERSION,
            keys::PROGRESS_TOKEN,
            keys::TRACEPARENT,
            keys::TRACESTATE,
            keys::BAGGAGE,
            keys::SUBSCRIPTION_ID,
            keys::CLIENT_INFO,
            keys::SERVER_INFO,
            keys::CLIENT_CAPABILITIES,
            keys::LOG_LEVEL,
            keys::RELATED_TASK,
        ];
        let mut meta = Map::new();
        for k in framework {
            meta.insert(k.into(), json!("v"));
        }
        meta.insert("com.acme/tenant".into(), json!("t-1"));
        let (consumed, propagated) = partition(meta);
        for k in framework {
            assert!(consumed.contains_key(k), "{k} must be framework-consumed");
        }
        assert_eq!(propagated.len(), 1);
        assert!(propagated.contains_key("com.acme/tenant"));
    }

    #[test]
    fn set_request_meta_creates_params_and_meta() {
        use crate::JsonRpcRequest;
        let mut msg: JsonRpcMessage = JsonRpcRequest::new(1, "tools/list", None).into();
        set_request_meta(&mut msg, "com.acme/tenant", json!("t-1"));
        set_request_meta(&mut msg, keys::PROTOCOL_VERSION, json!("2025-11-25"));
        let JsonRpcMessage::Request(r) = &msg else {
            unreachable!()
        };
        let meta = &r.params.as_ref().unwrap()["_meta"];
        assert_eq!(meta["com.acme/tenant"], "t-1");
        assert_eq!(meta[keys::PROTOCOL_VERSION], "2025-11-25");
    }

    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn extract_trace_context_requires_traceparent() {
        let mut meta = Map::new();
        meta.insert(keys::TRACESTATE.into(), json!("vendor=x"));
        assert!(extract_trace_context(&meta).is_none());
        meta.insert(keys::TRACEPARENT.into(), json!(PARENT));
        let tc = extract_trace_context(&meta).unwrap();
        assert_eq!(tc.traceparent, PARENT);
        assert_eq!(tc.tracestate.as_deref(), Some("vendor=x"));
        assert!(tc.baggage.is_none());
    }

    /// A trace context comes from the caller, and handlers and the gateway
    /// pass it on: only a well-formed W3C `traceparent` counts, and a
    /// `tracestate` or `baggage` past the W3C sizes, or carrying a control
    /// character, is dropped.
    #[test]
    fn only_a_well_formed_trace_context_is_kept() {
        let with = |parent: &str| {
            let mut meta = Map::new();
            meta.insert(keys::TRACEPARENT.into(), json!(parent));
            extract_trace_context(&meta)
        };
        for bad in [
            "00-abc-def-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\n",
        ] {
            assert!(with(bad).is_none(), "{bad}");
        }
        assert!(
            with("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-future").is_some(),
            "a later version may append fields"
        );

        let mut meta = Map::new();
        meta.insert(keys::TRACEPARENT.into(), json!(PARENT));
        meta.insert(keys::TRACESTATE.into(), json!("x".repeat(513)));
        meta.insert(keys::BAGGAGE.into(), json!("k=v\r\nInjected: 1"));
        let tc = extract_trace_context(&meta).unwrap();
        assert!(tc.tracestate.is_none(), "over 512 bytes");
        assert!(tc.baggage.is_none(), "a control character");
        meta.insert(keys::BAGGAGE.into(), json!("x".repeat(8193)));
        assert!(
            extract_trace_context(&meta).unwrap().baggage.is_none(),
            "over 8 KiB"
        );

        // W3C lists allow optional whitespace, a space or a tab, around
        // their commas; only a line break could end a header.
        meta.insert(keys::TRACESTATE.into(), json!("a=1,\tb=2"));
        meta.insert(keys::BAGGAGE.into(), json!("k=v,\tk2=v2"));
        let tc = extract_trace_context(&meta).unwrap();
        assert_eq!(tc.tracestate.as_deref(), Some("a=1,\tb=2"), "a tab");
        assert_eq!(tc.baggage.as_deref(), Some("k=v,\tk2=v2"), "a tab");
    }
}
