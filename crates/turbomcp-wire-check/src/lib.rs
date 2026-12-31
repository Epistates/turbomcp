//! Test support: every JSON-RPC message TurboMCP emits, checked against the
//! official MCP schema for the revision it goes out under.
//!
//! The typed round trips in `turbomcp-protocol` cover the generated types, but
//! much of what a server or client sends is built by hand (progress, listen
//! acknowledgements, error data, the `_meta` a client stamps on a `2026-07-28`
//! request). Wrapped in [`Checked`] (a server's service) or
//! [`CheckedTransport`] (a client's transport), a test fails on the first
//! message that does not conform, naming the definition and the violation.
//!
//! Only this side's output is checked. A test feeds in malformed input on
//! purpose, and what the peer sends is the peer's business; what this side
//! answers with is ours. Known extension messages use pinned extension schemas.
//! Unknown methods get envelope validation.
//!
//! The schemas are the ones `turbomcp-protocol`'s types are generated from,
//! vendored and drift-checked by `just codegen`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod extensions;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Instant;

use parking_lot::Mutex;
use serde_json::Value;
use turbomcp_core::{Extensions, JsonRpcMessage, McpRequest, ProtocolVersion, RequestId, codes};
use turbomcp_service::{ProtocolError, Transport, TransportCapabilities, WireVersion};

/// The `_meta` key a `2026-07-28` request names its revision under.
const VERSION_KEY: &str = turbomcp_core::meta::keys::PROTOCOL_VERSION;

macro_rules! schema {
    ($rev:literal) => {
        include_str!(concat!(
            "../../turbomcp-protocol/tests/fixtures/schema/",
            $rev,
            "/schema.json"
        ))
    };
}

static REVISIONS: LazyLock<Vec<(ProtocolVersion, Revision)>> = LazyLock::new(|| {
    vec![
        (
            ProtocolVersion::V2024_11_05,
            Revision::load(schema!("2024-11-05")),
        ),
        (
            ProtocolVersion::V2025_03_26,
            Revision::load(schema!("2025-03-26")),
        ),
        (
            ProtocolVersion::V2025_06_18,
            Revision::load(schema!("2025-06-18")),
        ),
        (
            ProtocolVersion::V2025_11_25,
            Revision::load(schema!("2025-11-25")),
        ),
        (
            ProtocolVersion::V2026_07_28,
            Revision::load(schema!("2026-07-28")),
        ),
    ]
});

/// One revision's schema, indexed by method.
struct Revision {
    root: Value,
    defs_key: &'static str,
    /// Method → the definition of a request carrying it.
    requests: HashMap<String, String>,
    /// Method → the definition of a notification carrying it.
    notifications: HashMap<String, String>,
    validators: Mutex<HashMap<String, Arc<jsonschema::Validator>>>,
}

impl Revision {
    fn load(raw: &str) -> Self {
        let root: Value = serde_json::from_str(raw).expect("a vendored schema is JSON");
        let defs_key = if root.get("$defs").is_some() {
            "$defs"
        } else {
            "definitions"
        };
        let mut requests = HashMap::new();
        let mut notifications = HashMap::new();
        for (name, def) in root[defs_key].as_object().expect("definitions") {
            let props = def
                .get("properties")
                .or_else(|| {
                    def["allOf"]
                        .as_array()?
                        .iter()
                        .find_map(|part| part.get("properties"))
                })
                .unwrap_or(&Value::Null);
            let Some(method) = props["method"]["const"].as_str() else {
                continue;
            };
            // Through 2025-06-18, method definitions describe only the body.
            // Later schemas include the envelope, so requiring an id there
            // keeps MRTR input requests out of the frame index.
            if name.ends_with("Request")
                && (defs_key == "definitions"
                    || props.get("id").is_some()
                    || def["allOf"][0]["$ref"] == "#/$defs/JSONRPCRequest")
            {
                requests.insert(method.to_owned(), name.clone());
            } else if name.ends_with("Notification") {
                notifications.insert(method.to_owned(), name.clone());
            }
        }
        Self {
            root,
            defs_key,
            requests,
            notifications,
            validators: Mutex::default(),
        }
    }

    fn has(&self, def: &str) -> bool {
        self.root[self.defs_key].get(def).is_some()
    }

    fn method_violations(
        &self,
        envelope: &str,
        definition: Option<&String>,
        message: &Value,
    ) -> Vec<String> {
        let Some(definition) = definition else {
            return self.violations(envelope, message);
        };
        let mut problems = self.violations(definition, message);
        if self.defs_key == "definitions" {
            problems.extend(self.violations(envelope, message));
        }
        problems
    }

    fn first_of<'a>(&self, defs: &[&'a str]) -> Option<&'a str> {
        defs.iter().copied().find(|def| self.has(def))
    }

    fn violations(&self, def: &str, instance: &Value) -> Vec<String> {
        let validator = if let Some(existing) = self.validators.lock().get(def).cloned() {
            existing
        } else {
            // Compile outside the lock so parallel tests don't serialize on
            // cloning the 500 KiB schema and compiling regexes.
            let mut schema = self.root.clone();
            schema["$ref"] = Value::String(format!("#/{}/{def}", self.defs_key));
            let compiled = Arc::new(
                jsonschema::options()
                    .offline()
                    .should_validate_formats(true)
                    .build(&schema)
                    .expect("a vendored schema compiles"),
            );
            let mut guard = self.validators.lock();
            guard.entry(def.to_owned()).or_insert(compiled).clone()
        };
        validator
            .iter_errors(instance)
            .map(|e| format!("{def}: {e} at {}", e.instance_path()))
            .collect()
    }

    /// The code-specific error definition `code` must satisfy, if this revision
    /// defines one (e.g. `UnsupportedProtocolVersionError`,
    /// `MissingRequiredClientCapabilityError`, `HeaderMismatchError`,
    /// `URLElicitationRequiredError`).
    fn error_def(&self, code: i32) -> Option<&'static str> {
        let candidate = match code {
            codes::HEADER_MISMATCH => "HeaderMismatchError",
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY => "MissingRequiredClientCapabilityError",
            codes::UNSUPPORTED_PROTOCOL_VERSION => "UnsupportedProtocolVersionError",
            codes::URL_ELICITATION_REQUIRED => "URLElicitationRequiredError",
            _ => return None,
        };
        self.has(candidate).then_some(candidate)
    }

    /// The definition a result answering `method` must satisfy.
    fn result_def(&self, method: &str, result: &Value) -> Option<String> {
        if result["resultType"] == "input_required" && self.has("InputRequiredResult") {
            return Some("InputRequiredResult".into());
        }
        if result.get("task").is_some_and(Value::is_object) && self.has("CreateTaskResult") {
            return Some("CreateTaskResult".into());
        }
        let request = self.requests.get(method)?;
        let own = format!("{}Result", request.strip_suffix("Request")?);
        if self.has(&own) {
            Some(own)
        } else {
            // `ping`, `logging/setLevel`, `resources/subscribe`: any result.
            self.has("Result").then(|| "Result".into())
        }
    }
}

fn revision(version: &ProtocolVersion) -> Option<&'static Revision> {
    REVISIONS
        .iter()
        .find(|(v, _)| v == version)
        .map(|(_, revision)| revision)
}

/// Panic unless `message`, sent under `version`, conforms. `answering` is the
/// method of the request a response answers.
///
/// # Panics
/// On an unsupported/unknown `version` or on the first nonconforming message,
/// with every violation in it.
pub fn check(version: &ProtocolVersion, message: &JsonRpcMessage, answering: Option<&str>) {
    let Some(rev) = revision(version) else {
        panic!("turbomcp-wire-check has no vendored schema for protocol version {version}");
    };
    let encoded = turbomcp_core::codec::Codec::encode(&turbomcp_core::codec::DefaultCodec, message)
        .expect("a message encodes through DefaultCodec");
    let json: Value = serde_json::from_slice(&encoded).expect("encoded message is valid JSON");
    // Enforce 2026-07-28 forbidden JSON-RPC error codes.
    if *version == ProtocolVersion::V2026_07_28
        && let JsonRpcMessage::Response(resp) = message
        && let Some(err) = &resp.error
    {
        let forbidden = err.code == codes::LEGACY_RESOURCE_NOT_FOUND
            || err.code == codes::URL_ELICITATION_REQUIRED
            || ((-32099..=-32020).contains(&err.code)
                && !matches!(
                    err.code,
                    codes::HEADER_MISMATCH
                        | codes::MISSING_REQUIRED_CLIENT_CAPABILITY
                        | codes::UNSUPPORTED_PROTOCOL_VERSION
                        | codes::NOT_FOUND
                        | codes::FORBIDDEN
                        | codes::RESOURCE_EXHAUSTED
                        | codes::UNSUPPORTED
                        | codes::CALLBACK_ENDPOINT_ERROR
                ));
        assert!(
            !forbidden,
            "wire-check ({version}): forbidden error code {} emitted on 2026-07-28: {json}",
            err.code
        );
    }
    let mut problems = match message {
        JsonRpcMessage::Request(r) => {
            rev.method_violations("JSONRPCRequest", rev.requests.get(&r.method), &json)
        }
        JsonRpcMessage::Notification(n) => rev.method_violations(
            "JSONRPCNotification",
            rev.notifications.get(&n.method),
            &json,
        ),
        JsonRpcMessage::Response(r) if r.error.is_some() => {
            let mut problems = rev
                .first_of(&["JSONRPCErrorResponse", "JSONRPCError"])
                .map(|def| rev.violations(def, &json))
                .unwrap_or_default();
            if let Some(err) = &r.error
                && let Some(def) = rev.error_def(err.code)
            {
                problems.extend(rev.violations(def, &json));
            }
            problems
        }
        JsonRpcMessage::Response(_) => {
            let mut problems = rev
                .first_of(&["JSONRPCResultResponse", "JSONRPCResponse"])
                .map(|def| rev.violations(def, &json))
                .unwrap_or_default();
            if let (Some(method), Some(result)) = (answering, json.get("result")) {
                if *version == ProtocolVersion::V2026_07_28
                    && method == "tools/call"
                    && result["resultType"] == "task"
                {
                    problems.extend(extensions::task_result(result));
                } else if let Some(def) = rev.result_def(method, result) {
                    problems.extend(rev.violations(&def, result));
                }
            }
            problems
        }
    };
    if *version == ProtocolVersion::V2026_07_28 {
        problems.extend(extensions::violations(&json, answering));
    }
    assert!(
        problems.is_empty(),
        "{version} message violates the schema{}:\n  {}\nmessage: {json:#}",
        answering
            .map(|m| format!(" (answering {m})"))
            .unwrap_or_default(),
        problems.join("\n  ")
    );
}

/// What a connection has settled: its revision once negotiated, and the
/// methods of the requests in flight, by id.
#[derive(Debug, Default)]
struct Session {
    version: Mutex<Option<ProtocolVersion>>,
    /// Requests this side sent, to read the peer's `initialize` answer.
    ours: Mutex<HashMap<RequestId, String>>,
    /// Requests the peer sent, to know what this side's responses answer.
    theirs: Mutex<HashMap<RequestId, String>>,
}

impl Session {
    fn version(&self) -> Option<ProtocolVersion> {
        self.version.lock().clone()
    }

    fn note_version(&self, version: ProtocolVersion) {
        let mut guard = self.version.lock();
        if guard.is_none() {
            *guard = Some(version);
        }
    }

    /// An `initialize` result settles the revision.
    fn settle(&self, method: Option<&str>, message: &JsonRpcMessage) {
        if method == Some("initialize")
            && let JsonRpcMessage::Response(r) = message
            && let Some(version) = r
                .result
                .as_ref()
                .and_then(|result| result["protocolVersion"].as_str())
        {
            *self.version.lock() = Some(ProtocolVersion::from_wire(version));
        }
    }
}

fn id_key(message: &JsonRpcMessage) -> Option<RequestId> {
    match message {
        JsonRpcMessage::Request(r) => Some(r.id.clone()),
        JsonRpcMessage::Response(r) => r.id.clone(),
        JsonRpcMessage::Notification(_) => None,
    }
}

/// The revision a `2026-07-28` request or notification names in its own `_meta`.
fn named_version(message: &JsonRpcMessage) -> Option<ProtocolVersion> {
    let params = match message {
        JsonRpcMessage::Request(r) => r.params.as_ref()?,
        JsonRpcMessage::Notification(n) => n.params.as_ref()?,
        JsonRpcMessage::Response(_) => return None,
    };
    let version = params.get("_meta")?.get(VERSION_KEY)?.as_str()?;
    Some(ProtocolVersion::from_wire(version))
}

/// The revision an `initialize` request proposes in `params.protocolVersion`.
fn initialize_version(message: &JsonRpcMessage) -> Option<ProtocolVersion> {
    let JsonRpcMessage::Request(r) = message else {
        return None;
    };
    if r.method != "initialize" {
        return None;
    }
    let version = r.params.as_ref()?.get("protocolVersion")?.as_str()?;
    Some(ProtocolVersion::from_wire(version))
}

/// A server's service whose every response is checked. Clones (the serve
/// driver makes one per request) share the connection's session.
#[derive(Debug)]
pub struct Checked<S> {
    inner: S,
    session: Arc<Session>,
}

impl<S: Clone> Clone for Checked<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            session: self.session.clone(),
        }
    }
}

impl<S> Checked<S> {
    /// Wrap a service so every response it returns is schema-checked.
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            session: Arc::default(),
        }
    }

    /// Wrap a service with an explicit initial protocol version.
    pub fn with_version(inner: S, version: ProtocolVersion) -> Self {
        let session = Session::default();
        session.note_version(version);
        Self {
            inner,
            session: Arc::new(session),
        }
    }

    /// Borrow the wrapped service.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Unwrap the inner service.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S> tower::Service<McpRequest> for Checked<S>
where
    S: tower::Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>,
    S::Future: Send + 'static,
{
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: McpRequest) -> Self::Future {
        let method = match &req.message {
            JsonRpcMessage::Request(r) => Some(r.method.clone()),
            _ => None,
        };
        let named = named_version(&req.message);
        let init_requested = initialize_version(&req.message);
        if let Some(ref v) = named
            && revision(v).is_some()
        {
            self.session.note_version(v.clone());
        }
        let session = self.session.clone();
        let answer = self.inner.call(req);
        Box::pin(async move {
            let out = answer.await?;
            if let Some(message) = &out {
                session.settle(method.as_deref(), message);
                if let Some(version) = named.or_else(|| session.version()).or(init_requested) {
                    if revision(&version).is_some() {
                        check(&version, message, method.as_deref());
                    } else if matches!(message, JsonRpcMessage::Response(r) if r.error.is_some()) {
                        // A server rejecting an unknown protocol version (e.g. -32022)
                        // still emits a standard JSON-RPC error envelope.
                        check(&ProtocolVersion::LATEST, message, method.as_deref());
                    } else {
                        panic!(
                            "server returned a non-error response for unknown protocol version {version}"
                        );
                    }
                }
            }
            Ok(out)
        })
    }
}

/// A client's transport whose every outgoing frame is checked.
#[derive(Debug)]
pub struct CheckedTransport<T> {
    inner: T,
    session: Arc<Session>,
}

impl<T> CheckedTransport<T> {
    /// Wrap a client transport so every outgoing frame is schema-checked.
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            session: Arc::default(),
        }
    }

    /// Wrap a client transport with an explicit initial protocol version.
    pub fn with_version(inner: T, version: ProtocolVersion) -> Self {
        let session = Session::default();
        session.note_version(version);
        Self {
            inner,
            session: Arc::new(session),
        }
    }

    /// Borrow the wrapped transport.
    pub fn get_ref(&self) -> &T {
        &self.inner
    }

    /// Mutably borrow the wrapped transport.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Unwrap the inner transport.
    pub fn into_inner(self) -> T {
        self.inner
    }

    fn outgoing(&self, message: &JsonRpcMessage, version: Option<ProtocolVersion>) {
        let answering = match message {
            JsonRpcMessage::Request(r) => {
                if let Some(id) = id_key(message) {
                    self.session.ours.lock().insert(id, r.method.clone());
                }
                None
            }
            JsonRpcMessage::Response(_) => {
                id_key(message).and_then(|id| self.session.theirs.lock().remove(&id))
            }
            JsonRpcMessage::Notification(_) => None,
        };
        let explicit = version.or_else(|| named_version(message));
        if let Some(ref v) = explicit
            && revision(v).is_some()
        {
            self.session.note_version(v.clone());
        }
        let init = initialize_version(message).filter(|v| revision(v).is_some());
        let version = explicit.or_else(|| self.session.version()).or(init);
        if let Some(version) = version
            && revision(&version).is_some()
        {
            check(&version, message, answering.as_deref());
        }
    }

    fn incoming(&self, message: &JsonRpcMessage) {
        if let Some(v) = named_version(message)
            && revision(&v).is_some()
        {
            self.session.note_version(v);
        }
        match message {
            JsonRpcMessage::Request(r) => {
                if let Some(id) = id_key(message) {
                    self.session.theirs.lock().insert(id, r.method.clone());
                }
            }
            JsonRpcMessage::Response(_) => {
                let method = id_key(message).and_then(|id| self.session.ours.lock().remove(&id));
                self.session.settle(method.as_deref(), message);
            }
            JsonRpcMessage::Notification(_) => {}
        }
    }
}

impl<T: Transport> Transport for CheckedTransport<T> {
    type Error = T::Error;

    fn capabilities(&self) -> TransportCapabilities {
        self.inner.capabilities()
    }

    fn send_with(
        &mut self,
        msg: JsonRpcMessage,
        facts: Extensions,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.outgoing(&msg, facts.get::<WireVersion>().map(|v| v.0.clone()));
        self.inner.send_with(msg, facts)
    }

    fn invalid_frame(error: Self::Error) -> Result<turbomcp_core::InvalidFrame, Self::Error> {
        T::invalid_frame(error)
    }

    fn send(
        &mut self,
        msg: JsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.outgoing(&msg, None);
        self.inner.send(msg)
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        let message = self.inner.recv().await?;
        if let Some(message) = &message {
            self.incoming(message);
        }
        Ok(message)
    }

    async fn recv_with(&mut self) -> Result<Option<(JsonRpcMessage, Extensions)>, Self::Error> {
        let received = self.inner.recv_with().await?;
        if let Some((message, _)) = &received {
            self.incoming(message);
        }
        Ok(received)
    }

    fn close(self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }

    fn graceful_shutdown(
        self,
        deadline: Instant,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.graceful_shutdown(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use turbomcp_core::{JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};

    const V0728: ProtocolVersion = ProtocolVersion::V2026_07_28;
    const V1125: ProtocolVersion = ProtocolVersion::V2025_11_25;

    fn result(value: serde_json::Value) -> JsonRpcMessage {
        JsonRpcResponse::success(1, value).into()
    }

    #[test]
    fn legacy_schemas_check_method_bodies_and_envelopes_separately() {
        for version in ProtocolVersion::CLIENT_STATEFUL {
            let rev = revision(version).unwrap();
            let def = rev.requests.get("tools/call");
            let missing_name = json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{}});
            let missing_id = json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"x"}});
            for invalid in [missing_name, missing_id] {
                assert!(
                    !rev.method_violations("JSONRPCRequest", def, &invalid)
                        .is_empty(),
                    "{version} accepted {invalid}"
                );
            }
            assert_eq!(
                rev.result_def("tools/call", &json!({})).as_deref(),
                Some("CallToolResult"),
                "{version}"
            );
        }
        assert!(
            !revision(&V0728)
                .unwrap()
                .requests
                .contains_key("sampling/createMessage")
        );
    }

    #[test]
    fn a_conforming_tool_result_passes() {
        let ok = json!({
            "content": [{ "type": "text", "text": "hi" }],
            "resultType": "complete"
        });
        check(&V0728, &result(ok), Some("tools/call"));
    }

    #[test]
    #[should_panic(expected = "CallToolResult")]
    fn a_result_is_checked_against_its_methods_definition() {
        check(
            &V1125,
            &result(json!({ "content": "not an array" })),
            Some("tools/call"),
        );
    }

    #[test]
    #[should_panic(expected = "ProgressNotification")]
    fn a_notification_is_checked() {
        let progress = JsonRpcNotification::new(
            "notifications/progress",
            Some(json!({ "progressToken": "t", "progress": "half" })),
        );
        check(&V1125, &progress.into(), None);
    }

    #[test]
    #[should_panic(expected = "CallToolRequest")]
    fn a_2026_request_without_its_meta_fails() {
        let call = JsonRpcRequest::new(1, "tools/call", Some(json!({ "name": "x" })));
        check(&V0728, &call.into(), None);
    }

    #[test]
    #[should_panic(expected = "CreateTaskResult")]
    fn a_task_handle_requires_more_than_a_discriminator() {
        check(
            &V0728,
            &result(json!({"resultType":"task"})),
            Some("tools/call"),
        );
    }

    #[test]
    #[should_panic(expected = "PollEventsRequest")]
    fn zero_event_limit_is_rejected_by_the_pinned_schema() {
        let call = JsonRpcRequest::new(
            1,
            "events/poll",
            Some(json!({
                "name":"deploys", "arguments":{}, "maxEvents":0,
                "_meta":{(super::VERSION_KEY):"2026-07-28"}
            })),
        );
        check(&V0728, &call.into(), None);
    }

    #[test]
    fn an_unknown_extension_method_is_checked_for_its_envelope_only() {
        let call = JsonRpcRequest::new(1, "io.example/whatever", Some(json!({ "any": 1 })));
        check(&V0728, &call.into(), None);
    }

    fn rpc_error(id: i64, code: i32, data: Option<serde_json::Value>) -> JsonRpcMessage {
        JsonRpcResponse::error(
            id,
            turbomcp_core::JsonRpcError {
                code,
                message: "error".into(),
                data,
            },
        )
        .into()
    }

    #[test]
    fn code_specific_errors_pass_when_data_conforms() {
        let unsupported = rpc_error(
            1,
            codes::UNSUPPORTED_PROTOCOL_VERSION,
            Some(json!({ "requested": "2099-01-01", "supported": ["2026-07-28"] })),
        );
        check(&V0728, &unsupported, Some("server/discover"));

        let missing_cap = rpc_error(
            2,
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            Some(json!({ "requiredCapabilities": { "sampling": {} } })),
        );
        check(&V0728, &missing_cap, Some("tools/call"));

        let url_elicit = rpc_error(
            3,
            codes::URL_ELICITATION_REQUIRED,
            Some(json!({
                "elicitations": [{
                    "mode": "url",
                    "elicitationId": "el-1",
                    "message": "Sign in",
                    "url": "https://example.com/auth"
                }]
            })),
        );
        check(&V1125, &url_elicit, Some("tools/call"));
    }

    #[test]
    #[should_panic(expected = "UnsupportedProtocolVersionError")]
    fn unsupported_protocol_version_error_without_data_fails() {
        let bad = rpc_error(1, codes::UNSUPPORTED_PROTOCOL_VERSION, None);
        check(&V0728, &bad, Some("server/discover"));
    }

    #[test]
    #[should_panic(expected = "MissingRequiredClientCapabilityError")]
    fn missing_capability_error_without_required_capabilities_fails() {
        let bad = rpc_error(
            1,
            codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            Some(json!({})),
        );
        check(&V0728, &bad, Some("tools/call"));
    }

    #[test]
    #[should_panic(expected = "URLElicitationRequiredError")]
    fn url_elicitation_required_without_elicitations_fails() {
        let bad = rpc_error(1, codes::URL_ELICITATION_REQUIRED, Some(json!({})));
        check(&V1125, &bad, Some("tools/call"));
    }

    #[test]
    fn older_revisions_index_and_validate_requests_and_results() {
        for version in [
            ProtocolVersion::V2024_11_05,
            ProtocolVersion::V2025_03_26,
            ProtocolVersion::V2025_06_18,
        ] {
            let rev = revision(&version).expect("vendored revision");
            assert!(
                rev.requests.contains_key("tools/call"),
                "{version} must index tools/call"
            );
            let call = JsonRpcRequest::new(
                1,
                "tools/call",
                Some(json!({ "name": "echo", "arguments": {} })),
            );
            check(&version, &call.into(), None);
            let ok = json!({ "content": [{ "type": "text", "text": "hi" }] });
            check(&version, &result(ok), Some("tools/call"));
        }
    }

    #[test]
    #[should_panic(expected = "CallToolRequest")]
    fn v2025_06_18_invalid_request_params_fail() {
        let bad = JsonRpcRequest::new(1, "tools/call", Some(json!({ "arguments": {} })));
        check(&ProtocolVersion::V2025_06_18, &bad.into(), None);
    }

    #[test]
    #[should_panic(expected = "CallToolResult")]
    fn v2025_06_18_invalid_result_fails() {
        check(
            &ProtocolVersion::V2025_06_18,
            &result(json!({ "content": "not an array" })),
            Some("tools/call"),
        );
    }

    #[test]
    fn sep_3415_error_codes_are_allowed_on_2026_07_28() {
        for code in [
            codes::NOT_FOUND,
            codes::FORBIDDEN,
            codes::RESOURCE_EXHAUSTED,
            codes::UNSUPPORTED,
            codes::CALLBACK_ENDPOINT_ERROR,
        ] {
            let err = rpc_error(1, code, Some(json!({ "detail": "events" })));
            check(&V0728, &err, Some("events/subscribe"));
        }
    }

    #[test]
    #[should_panic(expected = "forbidden error code")]
    fn unallocated_reserved_error_code_is_still_forbidden_on_2026_07_28() {
        let unallocated = rpc_error(1, codes::CALLBACK_ENDPOINT_ERROR - 1, None);
        check(&V0728, &unallocated, Some("tools/call"));
    }

    #[test]
    fn offline_schema_options_reject_network_and_file_refs() {
        for schema in [
            json!({
                "$id": "https://example.com/a.json",
                "$ref": "b.json"
            }),
            json!({
                "$ref": "file:///etc/passwd"
            }),
        ] {
            assert!(
                jsonschema::options()
                    .offline()
                    .should_validate_formats(true)
                    .build(&schema)
                    .is_err(),
                "offline options must refuse external $ref: {schema}"
            );
        }
    }
}
