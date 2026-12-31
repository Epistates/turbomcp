//! Wire-frame parsing: per-request context builders (draft `_meta` identity /
//! legacy session state) and the raw JSON-RPC param parsers shared by both
//! dispatch paths.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde_json::{Map, Value};

use turbomcp_core::{
    Extensions, Identity, Implementation, JsonRpcError, JsonRpcMessage, JsonRpcRequest,
    JsonRpcResponse, McpError, ProtocolVersion, RequestContext, budget, meta,
};
use turbomcp_protocol::{methods, neutral, version};
use turbomcp_service::ProtocolError;

use turbomcp_core::SessionId;

/// Resolve the session for a legacy request and build its [`RequestContext`]
/// (negotiated version + client info/capabilities from `initialize`, plus this
/// request's propagated `_meta`).
///
/// Three-way outcome, hence the nested `Result`:
/// - `Err(ProtocolError::UnknownSession)` — id supplied but not live; the HTTP
///   transport maps this to `404` so the client re-initializes (spec §Session
///   Management).
/// - `Ok(Err(response))` — no session id at all: the connection never ran
///   `initialize`, answered in-band as a JSON-RPC error.
/// - `Ok(Ok(ctx))` — live session.
pub(super) async fn legacy_context(
    shared: &super::Shared,
    req: &JsonRpcRequest,
    ext: &Extensions,
) -> Result<Result<RequestContext, JsonRpcMessage>, ProtocolError> {
    let Some(session) = ext.get::<SessionId>() else {
        let err = JsonRpcError {
            code: turbomcp_core::codes::NO_ACTIVE_SESSION,
            message: "server not initialized: send `initialize` first".to_owned(),
            data: None,
        };
        return Ok(Err(JsonRpcResponse::error(req.id.clone(), err).into()));
    };
    let sid = session.as_str();
    // The transport admitted the request on this session, and read it then.
    // If any session was terminated since admission, re-verify against the
    // backend so a `DELETE` racing between `admit()` and dispatch still yields
    // `UnknownSession` (HTTP 404).
    let current_epoch = shared.termination_epoch.load(Ordering::Acquire);
    let admitted = ext
        .get::<super::AdmittedSession>()
        .filter(|admitted| admitted.id == *session && admitted.admit_epoch == current_epoch)
        .map(|admitted| Arc::clone(&admitted.state));
    let state = match admitted {
        Some(state) => state,
        None => match shared.sessions.get(session).await? {
            Some(state) => state,
            None => return Err(ProtocolError::UnknownSession(sid.to_owned())),
        },
    };
    let identity = ext.get::<Identity>().cloned().unwrap_or_default();
    if state.owner != identity.principal_key() {
        return Err(ProtocolError::UnknownSession(sid.to_owned()));
    }
    // A session speaks the revision it negotiated. A request that states
    // another was routed by that claim, so its result would take the other
    // revision's shape while its handler saw this one's: refuse it instead.
    if let Some(stated) = version::request_protocol_version(req.params.as_ref())
        && stated != state.version
    {
        let err = McpError::invalid_request(format!(
            "this request states protocol version {stated}, but its session negotiated {}",
            state.version
        ))
        .to_jsonrpc_error(&state.version);
        return Ok(Err(JsonRpcResponse::error(req.id.clone(), err).into()));
    }
    let mut ctx = RequestContext::new(state.version.clone())
        .with_request_id(req.id.clone())
        .with_client_info(Arc::clone(&state.client_info))
        .with_identity(identity);
    ctx.client_capabilities = Some(Arc::clone(&state.client_capabilities));
    ctx.log_level = state.log_level;
    ctx.extensions = ext.clone();
    if let Some(m) = req
        .params
        .as_ref()
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
    {
        ctx.trace_context = meta::extract_trace_context(m);
        let (_consumed, propagated) = meta::partition(m.clone());
        ctx = ctx.with_propagated_meta(propagated);
    }
    Ok(Ok(ctx))
}

/// Build the per-request context from the wire frame and what its transport
/// attached: version, the draft's per-request client info/capabilities (`_meta`
/// keys), propagated user `_meta`, and the transport's identity and facts.
pub(super) fn build_context(req: &JsonRpcRequest, ext: &Extensions) -> RequestContext {
    let version =
        version::request_protocol_version(req.params.as_ref()).unwrap_or(ProtocolVersion::LATEST);
    let mut ctx = RequestContext::new(version)
        .with_request_id(req.id.clone())
        .with_identity(ext.get::<Identity>().cloned().unwrap_or_default());
    ctx.extensions = ext.clone();
    if let Some(meta) = req
        .params
        .as_ref()
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
    {
        ctx.trace_context = turbomcp_core::meta::extract_trace_context(meta);
        // One copy of the request's `_meta`, whose parts then move to where
        // they go.
        let (mut consumed, propagated) = turbomcp_core::meta::partition(meta.clone());
        // Everything the client said about itself, `description`, `icons`
        // and `websiteUrl` included — bounded identically to stateful
        // `initialize` so oversized icon data URIs cannot flood logs/telemetry.
        if let Some(raw_info) = consumed.remove(meta::keys::CLIENT_INFO) {
            if json_within_limit(&raw_info, super::handshake::MAX_CLIENT_INFO_BYTES) {
                if let Ok(info) = serde_json::from_value::<Implementation>(raw_info) {
                    ctx = ctx.with_client_info(info);
                }
            } else {
                tracing::warn!(
                    limit = super::handshake::MAX_CLIENT_INFO_BYTES,
                    "ignoring stateless `_meta.clientInfo` exceeding size limit"
                );
            }
        }
        if let Some(caps) = consumed.remove(meta::keys::CLIENT_CAPABILITIES) {
            ctx.client_capabilities = Some(Arc::new(caps));
        }
        ctx = ctx.with_propagated_meta(propagated);
    }
    ctx
}

/// Check whether `value`'s compact JSON encoding fits in `max` bytes without
/// allocating an intermediate buffer.
fn json_within_limit(value: &Value, max: usize) -> bool {
    struct CappedCounter {
        written: usize,
        limit: usize,
    }
    impl std::io::Write for CappedCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let next = self.written.saturating_add(buf.len());
            if next > self.limit {
                return Err(std::io::Error::other("size limit exceeded"));
            }
            self.written = next;
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = CappedCounter {
        written: 0,
        limit: max,
    };
    serde_json::to_writer(&mut counter, value).is_ok()
}

pub(super) fn parse_call_tool_params(
    params: Option<&Value>,
) -> Result<neutral::CallToolParams, McpError> {
    let params = params.ok_or_else(|| McpError::invalid_params("tools/call requires params"))?;
    let obj = params
        .as_object()
        .ok_or_else(|| McpError::invalid_params("invalid tools/call params: expected object"))?;
    let name = match obj.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(_) => {
            return Err(McpError::invalid_params(
                "invalid tools/call params: `name` must be a string",
            ));
        }
        None => {
            return Err(McpError::invalid_params(
                "invalid tools/call params: missing field `name`",
            ));
        }
    };
    let arguments = match obj.get("arguments") {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(McpError::invalid_params(
                "invalid tools/call params: `arguments` must be an object",
            ));
        }
    };
    Ok(neutral::CallToolParams::new(name, arguments))
}

/// The pagination cursor: a missing `params` or an absent (or `null`) `cursor`
/// is a first-page request. A cursor that is not a string is not one this
/// server issued — "Invalid cursors SHOULD result in an error with code
/// -32602" — rather than a quiet first page.
pub(super) fn parse_list_params(params: Option<&Value>) -> Result<neutral::ListParams, McpError> {
    match params.and_then(|p| p.get("cursor")) {
        None | Some(Value::Null) => Ok(neutral::ListParams::new()),
        Some(Value::String(cursor)) => Ok(neutral::ListParams::with_cursor(cursor.as_str())),
        Some(_) => Err(McpError::invalid_params("invalid cursor: not a string")),
    }
}

#[derive(Deserialize)]
struct RawReadResourceParams {
    uri: String,
}

/// Parse `logging/setLevel` params: `{ "level": <RFC 5424 level> }`. An
/// unrecognized level answers `-32602` (logging spec §Error Handling).
pub(super) fn parse_set_level_params(
    params: Option<&Value>,
) -> Result<turbomcp_core::LogLevel, McpError> {
    let level = params
        .and_then(|p| p.get("level"))
        .ok_or_else(|| McpError::invalid_params("logging/setLevel requires a level"))?;
    turbomcp_core::LogLevel::deserialize(level)
        .map_err(|_| McpError::invalid_params(format!("invalid log level: {level}")))
}

/// Parse the draft per-request log-level opt-in (`_meta`
/// `io.modelcontextprotocol/logLevel`). `Err` means present but unrecognized
/// — the logging spec says reject the request with `-32602`.
pub(super) fn extract_log_level(
    params: Option<&Value>,
) -> Result<Option<turbomcp_core::LogLevel>, McpError> {
    let Some(value) = params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(meta::keys::LOG_LEVEL))
    else {
        return Ok(None);
    };
    turbomcp_core::LogLevel::deserialize(value)
        .map(Some)
        .map_err(|_| McpError::invalid_params(format!("invalid logLevel: {value}")))
}

/// Extract the `uri` field shared by `resources/read|subscribe|unsubscribe`.
pub(super) fn parse_uri_param(params: Option<&Value>, method: &str) -> Result<String, McpError> {
    let params =
        params.ok_or_else(|| McpError::invalid_params(format!("{method} requires params")))?;
    let raw = RawReadResourceParams::deserialize(params)
        .map_err(|e| McpError::invalid_params(format!("invalid {method} params: {e}")))?;
    check_uri(&raw.uri)?;
    Ok(raw.uri)
}

/// Refuse a resource URI past [`budget::MAX_URI_BYTES`]. The server keeps a
/// subscription's URIs for the life of the session and matches a read's
/// against every template, so a megabyte URI costs a megabyte each time.
pub(super) fn check_uri(uri: &str) -> Result<(), McpError> {
    if uri.len() > budget::MAX_URI_BYTES {
        return Err(McpError::invalid_params(format!(
            "a resource URI can be at most {} bytes; this one is {}",
            budget::MAX_URI_BYTES,
            uri.len()
        )));
    }
    Ok(())
}

pub(super) fn parse_read_resource_params(
    params: Option<&Value>,
) -> Result<neutral::ReadResourceParams, McpError> {
    parse_uri_param(params, methods::request::RESOURCES_READ).map(neutral::ReadResourceParams::new)
}

#[derive(Deserialize)]
struct RawGetPromptParams {
    name: String,
    #[serde(default)]
    arguments: BTreeMap<String, String>,
}

pub(super) fn parse_get_prompt_params(
    params: Option<&Value>,
) -> Result<neutral::GetPromptParams, McpError> {
    let params = params.ok_or_else(|| McpError::invalid_params("prompts/get requires params"))?;
    let raw = RawGetPromptParams::deserialize(params)
        .map_err(|e| McpError::invalid_params(format!("invalid prompts/get params: {e}")))?;
    Ok(neutral::GetPromptParams::new(raw.name, raw.arguments))
}

#[derive(Deserialize)]
struct RawCompleteParams {
    #[serde(rename = "ref")]
    reference: RawCompletionRef,
    argument: RawCompletionArgument,
    #[serde(default)]
    context: Option<RawCompletionContext>,
}

#[derive(Deserialize)]
struct RawCompletionRef {
    #[serde(rename = "type")]
    type_: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    uri: Option<String>,
}

#[derive(Deserialize)]
struct RawCompletionArgument {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct RawCompletionContext {
    #[serde(default)]
    arguments: BTreeMap<String, String>,
}

pub(super) fn parse_complete_params(
    params: Option<&Value>,
) -> Result<neutral::CompleteParams, McpError> {
    let params =
        params.ok_or_else(|| McpError::invalid_params("completion/complete requires params"))?;
    let raw = RawCompleteParams::deserialize(params).map_err(|e| {
        McpError::invalid_params(format!("invalid completion/complete params: {e}"))
    })?;

    // The `ref` is a discriminated union keyed on `type` (`ref/prompt` carries
    // `name`; `ref/resource` carries `uri`).
    let reference = match raw.reference.type_.as_str() {
        "ref/prompt" => neutral::CompletionReference::prompt(
            raw.reference
                .name
                .ok_or_else(|| McpError::invalid_params("ref/prompt completion requires `name`"))?,
        ),
        "ref/resource" => {
            let uri = raw.reference.uri.ok_or_else(|| {
                McpError::invalid_params("ref/resource completion requires `uri`")
            })?;
            check_uri(&uri)?;
            neutral::CompletionReference::resource_template(uri)
        }
        other => {
            return Err(McpError::invalid_params(format!(
                "unknown completion ref type: {other}"
            )));
        }
    };

    let mut out = neutral::CompleteParams::new(
        reference,
        neutral::CompletionArgument::new(raw.argument.name, raw.argument.value),
    );
    if let Some(ctx) = raw.context {
        out.context_arguments = ctx.arguments;
    }
    Ok(out)
}
