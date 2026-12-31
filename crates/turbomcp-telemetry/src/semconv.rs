//! The OpenTelemetry MCP semantic conventions (`docs/gen-ai/mcp.md` in
//! `open-telemetry/semantic-conventions-genai`, development status), and what
//! both [`TraceContextLayer`](crate::TraceContextLayer) and
//! [`MetricsLayer`](crate::MetricsLayer) read off a request and its outcome.

use std::borrow::Cow;
use std::sync::OnceLock;

use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use turbomcp_core::{JsonRpcMessage, ProtocolVersion, codes, meta};
use turbomcp_protocol::methods::{notification, request};
use turbomcp_service::spi::TargetFound;

pub(crate) const MCP_METHOD_NAME: &str = "mcp.method.name";
pub(crate) const MCP_PROTOCOL_VERSION: &str = "mcp.protocol.version";
pub(crate) const MCP_SESSION_ID: &str = "mcp.session.id";
pub(crate) const MCP_RESOURCE_URI: &str = "mcp.resource.uri";
pub(crate) const JSONRPC_REQUEST_ID: &str = "jsonrpc.request.id";

/// Bucket boundaries for MCP duration histograms, in seconds: the
/// conventions' `explicit_bucket_boundaries`, the same for all four. The
/// SDK's defaults are millisecond-scale.
pub(crate) const DURATION_BOUNDARIES: [f64; 14] = [
    0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// Maximum length of `otel.status_description` recorded on a span.
pub(crate) const MAX_STATUS_DESCRIPTION: usize = 512;

/// Metric-safe label for `rpc.status_code`: standard JSON-RPC and
/// reserved server-error codes (`-32700`, `-32600..=-32603`, `-32099..=-32000`)
/// keep their numeric code; arbitrary remote application codes are bucketed to
/// `_OTHER` so a buggy or hostile peer cannot explode metric cardinality.
pub(crate) fn status_code_label(code: i32) -> Cow<'static, str> {
    match code {
        codes::PARSE_ERROR
        | codes::INVALID_REQUEST
        | codes::METHOD_NOT_FOUND
        | codes::INVALID_PARAMS
        | codes::INTERNAL_ERROR
        | -32099..=-32000 => Cow::Owned(code.to_string()),
        _ => Cow::Borrowed(OTHER),
    }
}

/// Strip userinfo, query string, and fragment from a resource URI so credentials
/// or tokens embedded in query parameters never leak to telemetry backends.
pub(crate) fn sanitize_uri(uri: &str) -> Cow<'_, str> {
    // Cut at the earliest `?` or `#` first.
    let without_qf = uri.split(['?', '#']).next().unwrap_or(uri);
    // Strip `userinfo@` inside an authority (`scheme://userinfo@host...`).
    // Only treat `://` as hierarchical when the prefix before it is a valid
    // RFC 3986 scheme (no `:` or `/`), so a non-hierarchical URI containing
    // `://` later in its path cannot bypass userinfo stripping.
    if let Some(scheme_end) = without_qf
        .find("://")
        .filter(|&i| !without_qf[..i].contains([':', '/']))
    {
        let auth_start = scheme_end + 3;
        let rest = &without_qf[auth_start..];
        let auth_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            let mut out = String::with_capacity(without_qf.len() - (at + 1));
            out.push_str(&without_qf[..auth_start]);
            out.push_str(&rest[at + 1..]);
            return Cow::Owned(out);
        }
    } else if let Some(colon) = without_qf.find(':') {
        // Non-hierarchical URIs with `scheme:user@host` (e.g. `mailto:`,
        // `acct:`, `sip:`): strip the user part before `@`.
        let rest = &without_qf[colon + 1..];
        let seg_end = rest.find('/').unwrap_or(rest.len());
        let head = &rest[..seg_end];
        if let Some(at) = head.rfind('@') {
            let mut out = String::with_capacity(without_qf.len() - (at + 1));
            out.push_str(&without_qf[..=colon]);
            out.push_str(&rest[at + 1..]);
            return Cow::Owned(out);
        }
    }
    Cow::Borrowed(without_qf)
}

/// The most of a request id recorded on a span.
const MAX_REQUEST_ID: usize = 128;

/// `id` as the `jsonrpc.request.id` attribute: a string id is the peer's to
/// choose and may be a megabyte long, which every span and exported trace
/// would otherwise carry; past [`MAX_REQUEST_ID`] bytes it is cut.
pub(crate) fn request_id(id: &turbomcp_core::RequestId) -> String {
    match id {
        turbomcp_core::RequestId::Number(n) => n.to_string(),
        turbomcp_core::RequestId::String(s) => {
            turbomcp_core::budget::shortened(s, MAX_REQUEST_ID).into_owned()
        }
    }
}
pub(crate) const GEN_AI_TOOL_NAME: &str = "gen_ai.tool.name";
pub(crate) const GEN_AI_PROMPT_NAME: &str = "gen_ai.prompt.name";
pub(crate) const GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";
pub(crate) const ERROR_TYPE: &str = "error.type";
pub(crate) const RPC_STATUS_CODE: &str = "rpc.status_code";
pub(crate) const NETWORK_TRANSPORT: &str = "network.transport";
pub(crate) const NETWORK_PROTOCOL_NAME: &str = "network.protocol.name";
pub(crate) const NETWORK_PROTOCOL_VERSION: &str = "network.protocol.version";
pub(crate) const CLIENT_ADDRESS: &str = "client.address";
pub(crate) const CLIENT_PORT: &str = "client.port";
/// The client's address as a keyed hash, when the policy redacts it: in
/// place of `client.address`, which holds addresses.
pub(crate) const TURBOMCP_CLIENT_ADDRESS_HASH: &str = "turbomcp.client.address_hash";
/// The caller's subject (`sub`), as a keyed hash unless the policy says
/// otherwise. Not an MCP convention attribute, so in this crate's own
/// namespace: `mcp.*` is the conventions', and an attribute they add later
/// under the same name could mean something else.
pub(crate) const TURBOMCP_IDENTITY_SUB: &str = "turbomcp.identity.sub";
/// The caller's claim keys, comma-separated (never their values).
pub(crate) const TURBOMCP_IDENTITY_CLAIMS: &str = "turbomcp.identity.claims";
pub(crate) const SERVER_ADDRESS: &str = "server.address";
pub(crate) const SERVER_PORT: &str = "server.port";

/// The low-cardinality network attributes, for metric labels and spans
/// alike: `network.transport` and, where there is one, the protocol.
pub(crate) fn network_labels(
    facts: &turbomcp_service::NetworkFacts,
) -> Vec<opentelemetry::KeyValue> {
    use opentelemetry::KeyValue;
    let mut labels = vec![KeyValue::new(NETWORK_TRANSPORT, facts.transport)];
    if let Some(name) = facts.protocol_name {
        labels.push(KeyValue::new(NETWORK_PROTOCOL_NAME, name));
    }
    if let Some(version) = facts.protocol_version {
        labels.push(KeyValue::new(NETWORK_PROTOCOL_VERSION, version));
    }
    labels
}

/// The OpenTelemetry catch-all value: for a method outside the known set (as
/// the HTTP conventions bucket unknown methods, since one series per made-up
/// name would let any caller blow up a backend's cardinality with cheap
/// `-32601`s), a status code outside the reserved ranges, and a tool error.
pub(crate) const OTHER: &str = "_OTHER";

/// `mcp.method.name` for `method`: its own name when it is a spec request or
/// notification or one in `extra`, `_OTHER` otherwise.
pub(crate) fn method_label(method: &str, extra: &[String]) -> Cow<'static, str> {
    if let Some(known) = request::ALL
        .iter()
        .chain(notification::ALL)
        .find(|m| **m == method)
    {
        return Cow::Borrowed(known);
    }
    if let Some(known) = extra.iter().find(|m| *m == method) {
        return Cow::Owned(known.clone());
    }
    Cow::Borrowed(OTHER)
}

/// `mcp.protocol.version`: a supported revision by name, `other` for any
/// other declared version (never the raw string, which the client chose), or
/// `None` when the message declares none.
pub(crate) fn protocol_version(msg: &JsonRpcMessage) -> Option<&'static str> {
    declared_version(msg).map(|version| version_label(&version))
}

/// The revision `msg` declares in its `_meta` (or in `params.protocolVersion`
/// for `initialize`), if it declares one.
pub(crate) fn declared_version(msg: &JsonRpcMessage) -> Option<ProtocolVersion> {
    let (method, params) = match msg {
        JsonRpcMessage::Request(r) => (Some(r.method.as_str()), r.params.as_ref()),
        JsonRpcMessage::Notification(n) => (Some(n.method.as_str()), n.params.as_ref()),
        JsonRpcMessage::Response(_) => (None, None),
    };
    let params = params?;
    if let Some(declared) = params
        .get("_meta")
        .and_then(|meta| meta.get(meta::keys::PROTOCOL_VERSION))
        .and_then(Value::as_str)
    {
        return Some(ProtocolVersion::from_wire(declared));
    }
    if method == Some(request::INITIALIZE)
        && let Some(declared) = params.get("protocolVersion").and_then(Value::as_str)
    {
        return Some(ProtocolVersion::from_wire(declared));
    }
    None
}

/// `mcp.protocol.version` for `version`: its name when supported, else
/// `other`.
pub(crate) fn version_label(version: &ProtocolVersion) -> &'static str {
    ProtocolVersion::SUPPORTED
        .iter()
        .find(|v| *v == version)
        .map_or("other", ProtocolVersion::as_str)
}

/// What a request is about: the convention's span-name target and the
/// attributes that come with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Tool(String),
    Prompt(String),
    Resource(String),
}

impl Target {
    pub(crate) fn of(msg: &JsonRpcMessage) -> Option<Self> {
        let JsonRpcMessage::Request(r) = msg else {
            return None;
        };
        Self::from_parts(&r.method, r.params.as_ref().and_then(Value::as_object))
    }

    /// The target of a request for `method` with `params`. The name or URI
    /// is the client's, so it is cut at the budget's limit before it reaches
    /// a span name, an attribute or a label.
    pub(crate) fn from_parts(
        method: &str,
        params: Option<&serde_json::Map<String, Value>>,
    ) -> Option<Self> {
        use turbomcp_core::budget::{MAX_NAME_BYTES, MAX_URI_BYTES, shortened};
        let field = |key: &str, max: usize| {
            params
                .and_then(|p| p.get(key))
                .and_then(Value::as_str)
                .map(|text| shortened(text, max).into_owned())
        };
        match method {
            request::TOOLS_CALL => field("name", MAX_NAME_BYTES).map(Self::Tool),
            request::PROMPTS_GET => field("name", MAX_NAME_BYTES).map(Self::Prompt),
            request::RESOURCES_READ
            | request::RESOURCES_SUBSCRIBE
            | request::RESOURCES_UNSUBSCRIBE => field("uri", MAX_URI_BYTES).map(Self::Resource),
            _ => None,
        }
    }

    /// The span-name suffix: "target SHOULD match `{gen_ai.tool.name}` or
    /// `{gen_ai.prompt.name}` when applicable" (a URI is not a low-cardinality
    /// target).
    pub(crate) fn span_suffix(&self) -> Option<&str> {
        match self {
            Self::Tool(name) | Self::Prompt(name) => Some(name),
            Self::Resource(_) => None,
        }
    }
}

/// How a request ended, as the conventions classify it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// `error.type`, when the operation failed.
    pub error_type: Option<Cow<'static, str>>,
    /// `rpc.status_code`, when the response carried an error code
    /// (whether or not it counts as a failure).
    pub status_code: Option<i32>,
    /// The span status description for a failure.
    pub message: Option<String>,
    /// Whether the request named something the server doesn't have
    /// (`-32601`/`-32602`): its target came from the client and isn't one of
    /// the server's own, so it stays off metric labels.
    pub unknown_target: bool,
}

/// "The following error codes ... SHOULD NOT be considered errors": the
/// caller's mistakes, not the server's.
fn counts_as_failure(code: i32) -> bool {
    !matches!(
        code,
        codes::PARSE_ERROR
            | codes::INVALID_REQUEST
            | codes::METHOD_NOT_FOUND
            | codes::INVALID_PARAMS
            | codes::LEGACY_RESOURCE_NOT_FOUND
            | codes::HEADER_MISMATCH
            | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
            | codes::UNSUPPORTED_PROTOCOL_VERSION
            | codes::NOT_FOUND
            | codes::FORBIDDEN
    )
}

/// The flag the server sets once it finds the request's tool, shared by
/// every layer that reads it: the one a layer outside this one attached, or
/// a new one. A layer that attached its own would hide the outer layer's
/// from the server.
pub(crate) fn target_found(extensions: &mut turbomcp_core::Extensions) -> TargetFound {
    if let Some(found) = extensions.get::<TargetFound>() {
        return found.clone();
    }
    let found = TargetFound::default();
    extensions.insert(found.clone());
    found
}

/// Whether `message` is a request the server answers with a JSON-RPC
/// response: every request but `subscriptions/listen`, whose acknowledgement
/// goes out through the connection's writer instead.
pub(crate) fn expects_response(message: &JsonRpcMessage) -> bool {
    matches!(message, JsonRpcMessage::Request(r)
        if r.method != turbomcp_protocol::methods::request::SUBSCRIPTIONS_LISTEN)
}

impl Outcome {
    /// Classify a finished request (checking `isError` only when `is_tool` is
    /// true, since only `CallToolResult` defines `isError`). A request that
    /// `expects_response` and got none was cancelled: the dispatcher answers
    /// nothing to one its client cancelled.
    pub(crate) fn of_for<E>(
        result: &Result<Option<JsonRpcMessage>, E>,
        is_tool: bool,
        expects_response: bool,
    ) -> Self {
        match result {
            Err(_) => Self::unanswered(OTHER),
            Ok(Some(JsonRpcMessage::Response(r))) => match &r.error {
                Some(error) => Self::rpc_error(error.code, &error.message),
                None if is_tool => r.result.as_ref().map(Self::result).unwrap_or_default(),
                None => Self::default(),
            },
            Ok(None) if expects_response => Self::unanswered("cancelled"),
            Ok(_) => Self::default(),
        }
    }

    /// Classify a finished request (assuming a tool result may carry `isError`).
    #[cfg(test)]
    pub(crate) fn of<E>(result: &Result<Option<JsonRpcMessage>, E>) -> Self {
        Self::of_for(result, true, true)
    }

    /// A JSON-RPC error response with `code`, as the server that sent it
    /// classifies it: the caller's mistakes are not its failures.
    pub(crate) fn rpc_error(code: i32, message: &str) -> Self {
        Self::error_response(code, message, counts_as_failure(code))
    }

    /// A JSON-RPC error response with `code`, as the client that received it
    /// classifies it: "All JSON-RPC error codes SHOULD be considered errors."
    /// A tool name the model made up is the caller's mistake to a server,
    /// and a call that failed to the client.
    pub(crate) fn client_rpc_error(code: i32, message: &str) -> Self {
        Self::error_response(code, message, true)
    }

    /// An HTTP response that ended the request with no JSON-RPC error to
    /// name it: "`error.type` SHOULD be set to the string representation of
    /// the HTTP status code". A status outside HTTP's range is `_OTHER`, so
    /// a server can't mint labels.
    #[cfg(feature = "client")]
    pub(crate) fn http_status(status: u16) -> Self {
        let error_type = if (100..=599).contains(&status) {
            Cow::Owned(status.to_string())
        } else {
            Cow::Borrowed(OTHER)
        };
        Self {
            error_type: Some(error_type),
            unknown_target: true,
            ..Self::default()
        }
    }

    fn error_response(code: i32, message: &str, failed: bool) -> Self {
        Self {
            error_type: failed.then(|| status_code_label(code)),
            status_code: Some(code),
            message: failed.then(|| {
                turbomcp_core::budget::shortened(message, MAX_STATUS_DESCRIPTION).into_owned()
            }),
            // Any error other than `INTERNAL_ERROR` (auth/permission/rate-limit
            // `-32000`, invalid params `-32602`, unknown method `-32601`, etc.)
            // may have been rejected before validating the tool/prompt target,
            // so keep client-supplied names off metric labels to bound cardinality.
            unknown_target: code != codes::INTERNAL_ERROR,
        }
    }

    /// A successful result: "When `CallToolResult` is returned with
    /// `isError` set to `true`, this attribute SHOULD be set to `_OTHER`."
    /// There is no JSON-RPC message to describe it, and the result's text is
    /// the tool's output, so the status carries no description.
    pub(crate) fn result(value: &Value) -> Self {
        let tool_error = value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if tool_error {
            Self::other(OTHER)
        } else {
            Self::default()
        }
    }

    /// Whether a request for `target` that ended this way may name it where
    /// cardinality counts: the span name and metric labels. The name is the
    /// client's until the server is known to have the target, and a client
    /// that makes names up must not mint a series or an operation per name.
    ///
    /// A tool or prompt is known once the call succeeded or the server reports
    /// it found it (`found`, which it sets before anything else can fail;
    /// without one, nothing proves it). A URI is never low-cardinality.
    pub(crate) fn names(&self, target: &Target, found: Option<&TargetFound>) -> bool {
        if self.unknown_target {
            return false;
        }
        match target {
            Target::Tool(_) | Target::Prompt(_) => {
                self.error_type.is_none() || found.is_some_and(TargetFound::is_set)
            }
            Target::Resource(_) => false,
        }
    }

    /// A failure with no JSON-RPC error to name it.
    pub(crate) fn other(error_type: &'static str) -> Self {
        Self {
            error_type: Some(Cow::Borrowed(error_type)),
            ..Self::default()
        }
    }

    /// A request the server never answered: abandoned mid-flight (`error`
    /// is `cancelled`), or failed in the service below the protocol. Nothing
    /// says the server knew the client's target, so it stays off metric
    /// labels.
    pub(crate) fn unanswered(error_type: &'static str) -> Self {
        Self {
            unknown_target: true,
            ..Self::other(error_type)
        }
    }
}

/// The key identities and session ids are hashed under before they reach
/// telemetry (HMAC-SHA256).
///
/// An unkeyed hash of an email or employee id is reversible with a dictionary
/// in microseconds by anyone who can read the trace backend, and under GDPR
/// it is still personal data. With a key, the hash correlates requests
/// without identifying anyone to someone who doesn't hold the key.
///
/// [`RedactionKey::per_process`] (the default) is random per process: values
/// correlate within one process and not across restarts or replicas. Share a
/// [`RedactionKey::new`] across a fleet to correlate across it, and keep it
/// secret like any key. It is wiped from memory when dropped, and neither
/// `Copy` nor comparable, so it doesn't spread into copies or leak through
/// timing.
#[derive(Clone)]
pub struct RedactionKey([u8; 32]);

impl Drop for RedactionKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

impl core::fmt::Debug for RedactionKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RedactionKey(..)")
    }
}

impl RedactionKey {
    /// A key you supply, to correlate redacted values across processes.
    #[must_use]
    pub fn new(key: [u8; 32]) -> Self {
        Self(key)
    }

    /// The process's own random key (the same one for every caller in the
    /// process).
    ///
    /// # Panics
    /// If the OS random source is unavailable.
    #[must_use]
    pub fn per_process() -> Self {
        static KEY: OnceLock<RedactionKey> = OnceLock::new();
        KEY.get_or_init(|| {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).expect("the OS random source is unavailable");
            let key = Self(bytes);
            zeroize::Zeroize::zeroize(&mut bytes);
            key
        })
        .clone()
    }

    /// `{prefix}:` and the first 64 bits of domain-separated
    /// `HMAC-SHA256(key, prefix || 0x00 || value)`, in hex.
    ///
    /// # Panics
    /// Never: HMAC takes a key of any length.
    #[must_use]
    pub fn redact(&self, prefix: &str, value: &str) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC accepts any key length");
        mac.update(prefix.as_bytes());
        mac.update(&[0]);
        mac.update(value.as_bytes());
        let digest = mac.finalize().into_bytes();
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(prefix.len() + 17);
        out.push_str(prefix);
        out.push(':');
        for &byte in &digest[..8] {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        out
    }
}

impl Default for RedactionKey {
    fn default() -> Self {
        Self::per_process()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use turbomcp_core::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};

    fn error(code: i32) -> Result<Option<JsonRpcMessage>, ()> {
        Ok(Some(
            JsonRpcResponse::error(
                1,
                JsonRpcError {
                    code,
                    message: "m".into(),
                    data: None,
                },
            )
            .into(),
        ))
    }

    #[test]
    fn caller_mistakes_are_not_failures_but_keep_their_code() {
        for code in [
            codes::PARSE_ERROR,
            codes::INVALID_REQUEST,
            codes::METHOD_NOT_FOUND,
            codes::INVALID_PARAMS,
            codes::LEGACY_RESOURCE_NOT_FOUND,
            codes::HEADER_MISMATCH,
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            codes::UNSUPPORTED_PROTOCOL_VERSION,
            codes::NOT_FOUND,
            codes::FORBIDDEN,
        ] {
            let o = Outcome::of(&error(code));
            assert_eq!(o.error_type, None, "{code}");
            assert_eq!(o.status_code, Some(code));
        }
        let o = Outcome::of(&error(codes::INTERNAL_ERROR));
        assert_eq!(o.error_type.as_deref(), Some("-32603"));
        assert_eq!(o.message.as_deref(), Some("m"));
    }

    #[test]
    fn initialize_falls_back_to_params_protocol_version() {
        let init: JsonRpcMessage = JsonRpcRequest::new(
            1,
            request::INITIALIZE,
            Some(json!({ "protocolVersion": "2025-11-25" })),
        )
        .into();
        assert_eq!(declared_version(&init), Some(ProtocolVersion::V2025_11_25));
        assert_eq!(protocol_version(&init), Some("2025-11-25"));

        // An unknown protocolVersion is bucketed to `other`.
        let unknown_init: JsonRpcMessage = JsonRpcRequest::new(
            2,
            request::INITIALIZE,
            Some(json!({ "protocolVersion": "2099-01-01" })),
        )
        .into();
        assert_eq!(protocol_version(&unknown_init), Some("other"));

        // `_meta` takes precedence when present.
        let meta_init: JsonRpcMessage = JsonRpcRequest::new(
            3,
            request::INITIALIZE,
            Some(json!({
                "protocolVersion": "2025-06-18",
                "_meta": { meta::keys::PROTOCOL_VERSION: "2025-11-25" }
            })),
        )
        .into();
        assert_eq!(
            declared_version(&meta_init),
            Some(ProtocolVersion::V2025_11_25)
        );

        // Non-initialize requests do not read `params.protocolVersion`.
        let other: JsonRpcMessage = JsonRpcRequest::new(
            4,
            request::TOOLS_LIST,
            Some(json!({ "protocolVersion": "2025-11-25" })),
        )
        .into();
        assert_eq!(declared_version(&other), None);
    }

    #[test]
    fn a_tool_error_result_is_other() {
        let r: Result<_, ()> = Ok(Some(
            JsonRpcResponse::success(1, json!({ "content": [], "isError": true })).into(),
        ));
        assert_eq!(Outcome::of(&r).error_type.as_deref(), Some("_OTHER"));
        let ok: Result<_, ()> = Ok(Some(
            JsonRpcResponse::success(1, json!({ "content": [] })).into(),
        ));
        assert_eq!(Outcome::of(&ok), Outcome::default());
    }

    /// Only an answer says the server knew the target; without one, the
    /// client's name stays off metric labels.
    #[test]
    fn an_unanswered_request_keeps_its_target_off_labels() {
        let failed: Result<Option<JsonRpcMessage>, ()> = Err(());
        assert!(Outcome::of(&failed).unknown_target);
        assert!(Outcome::unanswered("cancelled").unknown_target);
        assert!(!Outcome::of(&error(codes::INTERNAL_ERROR)).unknown_target);
    }

    #[test]
    fn a_long_target_is_cut_at_the_budget() {
        let max = turbomcp_core::budget::MAX_NAME_BYTES;
        let call: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "n".repeat(max * 4) })),
        )
        .into();
        let Some(Target::Tool(name)) = Target::of(&call) else {
            panic!("a tool target")
        };
        assert_eq!(name, format!("{}…", "n".repeat(max)));
    }

    #[test]
    fn targets_name_tools_and_prompts_but_not_uris() {
        let call: JsonRpcMessage =
            JsonRpcRequest::new(1, "tools/call", Some(json!({ "name": "add" }))).into();
        assert_eq!(Target::of(&call), Some(Target::Tool("add".into())));
        assert_eq!(Target::of(&call).unwrap().span_suffix(), Some("add"));
        let read: JsonRpcMessage =
            JsonRpcRequest::new(1, "resources/read", Some(json!({ "uri": "file://x" }))).into();
        assert_eq!(Target::of(&read).unwrap().span_suffix(), None);
    }

    /// The redacted form doesn't reveal the value, depends on the key, and is
    /// stable under one key.
    #[test]
    fn redaction_is_keyed() {
        let a = RedactionKey::new([1; 32]);
        let b = RedactionKey::new([2; 32]);
        let alice = a.redact("sub", "alice@example.com");
        assert!(alice.starts_with("sub:") && alice.len() == 4 + 16);
        assert!(!alice.contains("alice"));
        assert_eq!(alice, a.redact("sub", "alice@example.com"));
        assert_ne!(alice, b.redact("sub", "alice@example.com"));
        assert_eq!(
            RedactionKey::per_process().redact("sub", "alice"),
            RedactionKey::per_process().redact("sub", "alice"),
        );
    }

    #[test]
    fn sanitize_uri_strips_userinfo_query_and_fragment_safely() {
        assert_eq!(
            sanitize_uri("https://user:secret@mcp.example.com/path?token=xyz#frag"),
            "https://mcp.example.com/path"
        );
        assert_eq!(
            sanitize_uri("mailto:alice@example.com/http://other.example?secret=1"),
            "mailto:example.com/http://other.example"
        );
        assert_eq!(
            sanitize_uri("file:///Users/alice@corp.com/notes.txt"),
            "file:///Users/alice@corp.com/notes.txt"
        );
        assert_eq!(
            sanitize_uri("https://example.com/a@b/c"),
            "https://example.com/a@b/c"
        );
    }
}
