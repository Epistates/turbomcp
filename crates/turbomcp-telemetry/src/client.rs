//! [`ClientTelemetry`] — the client half (feature `client`): an OpenTelemetry
//! `CLIENT` span and an `mcp.client.operation.duration` measurement for each
//! request and notification a [`Client`](turbomcp_client::Client) sends, with
//! the span's trace context injected into its `params._meta` so the server's
//! span continues it; and a `SERVER` span and an
//! `mcp.server.operation.duration` measurement for each request and
//! notification the server sends the client (sampling, elicitation, roots,
//! log messages, progress, list changes), as the conventions describe "the
//! processing of the MCP request or notification initiated by the peer".
//!
//! ```ignore
//! use std::sync::Arc;
//! use turbomcp_client::ClientBuilder;
//! use turbomcp_telemetry::ClientTelemetry;
//!
//! let client = ClientBuilder::new("agent", "1.0")
//!     .with_observer(Arc::new(ClientTelemetry::new()))
//!     .connect(transport)
//!     .await?;
//! ```
//!
//! Spans and measurements follow the same MCP semantic conventions as the
//! server half: `{mcp.method.name} {target}` span names, `mcp.method.name`,
//! `mcp.protocol.version`, `jsonrpc.request.id`, the call's tool/prompt/URI,
//! and `error.type` / `rpc.status_code` on failures. A request the
//! caller abandons (dropped, cancelled) records `error.type = cancelled`.

use std::sync::Arc;
use std::time::Instant;

use opentelemetry::metrics::Histogram;
use opentelemetry::{KeyValue, global};
use serde_json::{Map, Value};
use tracing::field::Empty;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use turbomcp_client::{
    ClientError, InboundRequest, InboundScope, OutboundRequest, RequestObserver, RequestScope,
};
use turbomcp_core::JsonRpcError;

use crate::propagation;
use crate::semconv::{self, DURATION_BOUNDARIES, Outcome, Target};

/// Client-side tracing and metrics, registered with
/// [`ClientBuilder::with_observer`](turbomcp_client::ClientBuilder::with_observer).
#[derive(Clone)]
pub struct ClientTelemetry {
    duration: Histogram<f64>,
    served: Histogram<f64>,
    session_duration: Histogram<f64>,
    extra_methods: Arc<[String]>,
    include_server_address_metrics: bool,
    policy: crate::SpanPolicy,
}

impl core::fmt::Debug for ClientTelemetry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClientTelemetry").finish_non_exhaustive()
    }
}

impl Default for ClientTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientTelemetry {
    /// Build it, reading the histogram from the global meter provider.
    #[must_use]
    pub fn new() -> Self {
        Self::with_meter(&global::meter("turbomcp"))
    }

    /// Build against a specific [`Meter`](opentelemetry::metrics::Meter)
    /// rather than the global meter provider.
    #[must_use]
    pub fn with_meter(meter: &opentelemetry::metrics::Meter) -> Self {
        let duration = meter
            .f64_histogram("mcp.client.operation.duration")
            .with_description(
                "Duration of an MCP request as observed by the sender, from sending it until \
                 its response is received.",
            )
            .with_unit("s")
            .with_boundaries(DURATION_BOUNDARIES.to_vec())
            .build();
        let served = meter
            .f64_histogram("mcp.server.operation.duration")
            .with_description(
                "Duration of an MCP request or notification as observed by the receiver, \
                 from receipt until the result or acknowledgement is sent.",
            )
            .with_unit("s")
            .with_boundaries(DURATION_BOUNDARIES.to_vec())
            .build();
        let session_duration = meter
            .f64_histogram("mcp.client.session.duration")
            .with_description("The duration of the MCP session as observed by the MCP client.")
            .with_unit("s")
            .with_boundaries(DURATION_BOUNDARIES.to_vec())
            .build();
        Self {
            duration,
            served,
            session_duration,
            extra_methods: Arc::from([]),
            include_server_address_metrics: false,
            policy: crate::SpanPolicy::default(),
        }
    }

    /// Control whether `server.address` and `server.port` are attached as
    /// metric labels (default `false` to keep metric cardinality bounded across
    /// dynamic multi-host proxies/clients; opt in for fixed-server clients).
    #[must_use]
    pub fn with_server_address_metrics(mut self, include: bool) -> Self {
        self.include_server_address_metrics = include;
        self
    }

    /// Configure the [`SpanPolicy`](crate::SpanPolicy) governing resource URI
    /// redaction, error description recording on client spans, and whether
    /// requests carry the current baggage (they don't by default).
    #[must_use]
    pub fn with_policy(mut self, policy: crate::SpanPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Name these methods in `mcp.method.name` too (an extension's, say).
    #[must_use]
    pub fn with_methods<I, M>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = M>,
        M: Into<String>,
    {
        let mut all: Vec<String> = self.extra_methods.to_vec();
        all.extend(methods.into_iter().map(Into::into));
        self.extra_methods = all.into();
        self
    }
}

impl RequestObserver for ClientTelemetry {
    fn start(&self, request: &OutboundRequest<'_>) -> Box<dyn RequestScope> {
        let method = semconv::method_label(request.method, &self.extra_methods);
        let target = Target::from_parts(request.method, request.params);
        let name = match target.as_ref().and_then(Target::span_suffix) {
            Some(suffix) => format!("{method} {suffix}"),
            None => method.to_string(),
        };
        let span = tracing::info_span!(
            "mcp.client",
            otel.name = name.as_str(),
            otel.kind = "client",
            otel.status_code = Empty,
            otel.status_description = Empty,
            "mcp.method.name" = method.as_ref(),
            "mcp.protocol.version" = Empty,
            "mcp.resource.uri" = Empty,
            "jsonrpc.request.id" = Empty,
            "gen_ai.tool.name" = Empty,
            "gen_ai.prompt.name" = Empty,
            "gen_ai.operation.name" = Empty,
            "error.type" = Empty,
            "rpc.status_code" = Empty,
            "network.transport" = Empty,
            "network.protocol.name" = Empty,
            "network.protocol.version" = Empty,
            "server.address" = Empty,
            "server.port" = Empty,
        );
        if let Some(id) = request.id {
            span.record(semconv::JSONRPC_REQUEST_ID, semconv::request_id(id));
        }
        let mut base = vec![KeyValue::new(
            semconv::MCP_METHOD_NAME,
            method.clone().into_owned(),
        )];
        if let Some(network) = request.network {
            for label in peer_labels(network, true) {
                match &label.value {
                    opentelemetry::Value::I64(port) => span.record(label.key.as_str(), *port),
                    value => span.record(label.key.as_str(), value.as_str().as_ref()),
                };
            }
            base.extend(peer_labels(network, self.include_server_address_metrics));
        }
        if let Some(version) = request.protocol_version {
            let version = semconv::version_label(version);
            span.record(semconv::MCP_PROTOCOL_VERSION, version);
            base.push(KeyValue::new(semconv::MCP_PROTOCOL_VERSION, version));
        }
        match &target {
            Some(Target::Tool(name)) => {
                span.record(semconv::GEN_AI_TOOL_NAME, name.as_str());
                span.record(semconv::GEN_AI_OPERATION_NAME, "execute_tool");
            }
            Some(Target::Prompt(name)) => {
                span.record(semconv::GEN_AI_PROMPT_NAME, name.as_str());
            }
            Some(Target::Resource(uri)) => match self.policy.resource_uri {
                crate::ResourceUriPolicy::Sanitized => {
                    let sanitized = semconv::sanitize_uri(uri);
                    span.record(semconv::MCP_RESOURCE_URI, sanitized.as_ref());
                }
                crate::ResourceUriPolicy::Redacted => {
                    span.record(
                        semconv::MCP_RESOURCE_URI,
                        self.policy.key.redact("uri", uri),
                    );
                }
                crate::ResourceUriPolicy::Raw => {
                    span.record(semconv::MCP_RESOURCE_URI, uri.as_str());
                }
            },
            None => {}
        }
        // "Instrumentations SHOULD propagate context ... by injecting it into
        // the MCP request `params._meta`": this span's, so the server's span
        // is its child.
        let mut meta = Map::new();
        if self.policy.inject_baggage {
            propagation::inject_with_baggage(&span.context(), &mut meta);
        } else {
            propagation::inject(&span.context(), &mut meta);
        }
        Box::new(ClientScope {
            span,
            meta,
            base,
            target,
            duration: self.duration.clone(),
            start: Instant::now(),
            record_error_descriptions: self.policy.record_error_descriptions,
            finished: false,
        })
    }

    fn receive(&self, request: &InboundRequest<'_>) -> Box<dyn InboundScope> {
        let method = semconv::method_label(request.method, &self.extra_methods);
        let span = tracing::info_span!(
            "mcp.server",
            otel.name = method.as_ref(),
            otel.kind = "server",
            otel.status_code = Empty,
            otel.status_description = Empty,
            "mcp.method.name" = method.as_ref(),
            "mcp.protocol.version" = Empty,
            "jsonrpc.request.id" = Empty,
            "error.type" = Empty,
            "rpc.status_code" = Empty,
            "network.transport" = Empty,
            "network.protocol.name" = Empty,
            "network.protocol.version" = Empty,
        );
        if let Some(id) = request.id {
            span.record(semconv::JSONRPC_REQUEST_ID, semconv::request_id(id));
        }
        let mut base = vec![KeyValue::new(semconv::MCP_METHOD_NAME, method.into_owned())];
        // The peer is the server: `client.address` would be this process.
        if let Some(network) = request.network {
            for label in semconv::network_labels(network) {
                span.record(label.key.as_str(), label.value.as_str().as_ref());
                base.push(label);
            }
        }
        if let Some(version) = request.protocol_version {
            let version = semconv::version_label(version);
            span.record(semconv::MCP_PROTOCOL_VERSION, version);
            base.push(KeyValue::new(semconv::MCP_PROTOCOL_VERSION, version));
        }
        if let Some(meta) = request
            .params
            .and_then(|params| params.get("_meta"))
            .and_then(Value::as_object)
        {
            propagation::adopt_parent(&span, meta, &self.policy);
        }
        Box::new(ClientScope {
            span,
            meta: Map::new(),
            base,
            target: None,
            duration: self.served.clone(),
            start: Instant::now(),
            record_error_descriptions: self.policy.record_error_descriptions,
            finished: false,
        })
    }

    fn closed(&self, session: &turbomcp_client::ClosedSession<'_>) {
        // A session's attributes are fewer than an operation's: the
        // protocol's name, but not the transport or the protocol's version.
        let mut labels = Vec::new();
        if let Some(network) = session.network {
            if let Some(name) = network.protocol_name {
                labels.push(KeyValue::new(semconv::NETWORK_PROTOCOL_NAME, name));
            }
            labels.extend(server_labels(network, self.include_server_address_metrics));
        }
        if let Some(version) = session.protocol_version {
            labels.push(KeyValue::new(
                semconv::MCP_PROTOCOL_VERSION,
                semconv::version_label(version),
            ));
        }
        self.session_duration
            .record(session.duration.as_secs_f64(), &labels);
    }
}

/// The network labels and optionally the server's address.
fn peer_labels(network: &turbomcp_service::NetworkFacts, include_peer: bool) -> Vec<KeyValue> {
    let mut labels = semconv::network_labels(network);
    labels.extend(server_labels(network, include_peer));
    labels
}

/// The server's address and port, when `include` and the transport knows
/// them.
fn server_labels(network: &turbomcp_service::NetworkFacts, include: bool) -> Vec<KeyValue> {
    let mut labels = Vec::new();
    if include && let Some(address) = &network.peer_address {
        labels.push(KeyValue::new(semconv::SERVER_ADDRESS, address.clone()));
        if let Some(port) = network.peer_port {
            labels.push(KeyValue::new(semconv::SERVER_PORT, i64::from(port)));
        }
    }
    labels
}

struct ClientScope {
    span: tracing::Span,
    meta: Map<String, Value>,
    base: Vec<KeyValue>,
    target: Option<Target>,
    duration: Histogram<f64>,
    start: Instant,
    record_error_descriptions: bool,
    finished: bool,
}

impl ClientScope {
    fn record(&mut self, outcome: &Outcome) {
        self.finished = true;
        if let Some(code) = outcome.status_code {
            self.span.record(semconv::RPC_STATUS_CODE, code.to_string());
        }
        if let Some(error_type) = &outcome.error_type {
            self.span.record(semconv::ERROR_TYPE, error_type.as_ref());
            self.span.record("otel.status_code", "ERROR");
            if self.record_error_descriptions
                && let Some(message) = &outcome.message
            {
                self.span
                    .record("otel.status_description", message.as_str());
            }
        }
        let mut labels = std::mem::take(&mut self.base);
        match &self.target {
            Some(Target::Tool(name)) => {
                labels.push(KeyValue::new(
                    semconv::GEN_AI_OPERATION_NAME,
                    "execute_tool",
                ));
                if !outcome.unknown_target {
                    labels.push(KeyValue::new(semconv::GEN_AI_TOOL_NAME, name.clone()));
                }
            }
            Some(Target::Prompt(name)) if !outcome.unknown_target => {
                labels.push(KeyValue::new(semconv::GEN_AI_PROMPT_NAME, name.clone()));
            }
            _ => {}
        }
        if let Some(error_type) = &outcome.error_type {
            labels.push(KeyValue::new(semconv::ERROR_TYPE, error_type.to_string()));
        }
        if let Some(code) = outcome.status_code {
            labels.push(KeyValue::new(
                semconv::RPC_STATUS_CODE,
                semconv::status_code_label(code).into_owned(),
            ));
        }
        self.duration
            .record(self.start.elapsed().as_secs_f64(), &labels);
    }
}

/// How a client-side failure is classified: by its JSON-RPC error when it
/// has one, else by the HTTP status that ended it, else by what went wrong.
fn client_outcome(error: &ClientError) -> Outcome {
    if let Some(rpc) = error.as_rpc() {
        return Outcome::client_rpc_error(rpc.code, &rpc.message);
    }
    let mut outcome = match error {
        ClientError::Http(failure) => Outcome::http_status(failure.status),
        ClientError::Timeout => Outcome::unanswered("timeout"),
        ClientError::Cancelled => Outcome::unanswered("cancelled"),
        ClientError::Closed | ClientError::StreamLost => Outcome::unanswered("connection_lost"),
        _ => Outcome::unanswered(semconv::OTHER),
    };
    // Cut as the server's are: a client error can carry an authorization
    // server's `error_description`, or a whole body.
    outcome.message = Some(
        turbomcp_core::budget::shortened(&error.to_string(), semconv::MAX_STATUS_DESCRIPTION)
            .into_owned(),
    );
    outcome
}

/// How a finished client request is classified: `isError` only on a tool
/// call, since only `CallToolResult` defines it.
fn outcome_of(target: Option<&Target>, outcome: Result<&Value, &ClientError>) -> Outcome {
    match outcome {
        Ok(value) if matches!(target, Some(Target::Tool(_))) => Outcome::result(value),
        Ok(_) => Outcome::default(),
        Err(error) => client_outcome(error),
    }
}

impl RequestScope for ClientScope {
    fn meta(&self) -> Map<String, Value> {
        self.meta.clone()
    }

    fn finish(mut self: Box<Self>, outcome: Result<&Value, &ClientError>) {
        let outcome = outcome_of(self.target.as_ref(), outcome);
        self.record(&outcome);
    }
}

/// What the client answered a request from the server, classified as the
/// receiver of a request classifies it: a code that says the sender erred is
/// not the receiver's failure.
impl InboundScope for ClientScope {
    fn span(&self) -> tracing::Span {
        self.span.clone()
    }

    fn finish(mut self: Box<Self>, outcome: Result<&Value, &JsonRpcError>) {
        let outcome = match outcome {
            Ok(_) => Outcome::default(),
            Err(error) => Outcome::rpc_error(error.code, &error.message),
        };
        self.record(&outcome);
    }
}

impl Drop for ClientScope {
    fn drop(&mut self) {
        if !self.finished {
            self.record(&Outcome::unanswered("cancelled"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "If the span status is set to `ERROR`, the status description SHOULD
    /// match the `JSONRPCError.message`", cut to the same 512 bytes as the
    /// server's: a client error can carry an authorization server's
    /// `error_description`, or a whole body.
    #[test]
    fn a_long_client_error_is_cut_for_the_status_description() {
        let error = ClientError::Protocol("x".repeat(10_000));
        let outcome = outcome_of(None, Err(&error));
        let message = outcome.message.expect("a description");
        assert!(
            message.len() <= semconv::MAX_STATUS_DESCRIPTION + 3,
            "{} bytes",
            message.len()
        );
    }

    /// "All JSON-RPC error codes SHOULD be considered errors" on a client
    /// span: the codes a server doesn't count against itself (a tool name
    /// the model made up is `-32602`) are still calls that failed.
    #[test]
    fn every_json_rpc_error_is_a_failed_call() {
        use turbomcp_core::{JsonRpcError, codes};
        for code in [
            codes::PARSE_ERROR,
            codes::INVALID_REQUEST,
            codes::METHOD_NOT_FOUND,
            codes::INVALID_PARAMS,
            codes::LEGACY_RESOURCE_NOT_FOUND,
            codes::INTERNAL_ERROR,
            42,
        ] {
            let error = ClientError::Rpc(JsonRpcError {
                code,
                message: "no".into(),
                data: None,
            });
            let outcome = outcome_of(None, Err(&error));
            assert_eq!(outcome.status_code, Some(code));
            assert_eq!(
                outcome.error_type.as_deref(),
                Some(semconv::status_code_label(code).as_ref()),
                "{code}"
            );
            assert_eq!(outcome.message.as_deref(), Some("no"));
        }
    }

    /// "When an HTTP response ends the operation in error without a JSON-RPC
    /// error code, `error.type` SHOULD be set to the string representation
    /// of the HTTP status code."
    #[test]
    fn an_http_failure_without_a_json_rpc_error_is_its_status() {
        use turbomcp_core::{JsonRpcError, codes};
        use turbomcp_service::HttpFailure;
        let bare = ClientError::Http(Box::new(HttpFailure::new(503, "unavailable")));
        let outcome = outcome_of(None, Err(&bare));
        assert_eq!(outcome.error_type.as_deref(), Some("503"));
        assert_eq!(outcome.status_code, None);

        let rpc = ClientError::Http(Box::new(HttpFailure::new(400, "bad").with_rpc(
            JsonRpcError {
                code: codes::INVALID_PARAMS,
                message: "unknown tool".into(),
                data: None,
            },
        )));
        let outcome = outcome_of(None, Err(&rpc));
        assert_eq!(outcome.error_type.as_deref(), Some("-32602"));
        assert_eq!(outcome.status_code, Some(codes::INVALID_PARAMS));

        // A status outside HTTP's range is the server's to make up, so it
        // shares one label.
        let odd = ClientError::Http(Box::new(HttpFailure::new(1234, "odd")));
        assert_eq!(
            outcome_of(None, Err(&odd)).error_type.as_deref(),
            Some("_OTHER")
        );
    }

    /// Only `CallToolResult` defines `isError`: a result of another method
    /// that happens to carry the key is no tool error.
    #[test]
    fn is_error_counts_only_on_a_tool_call() {
        let result = serde_json::json!({ "isError": true, "contents": [] });
        let read = Target::Resource("file:///a".into());
        assert_eq!(outcome_of(Some(&read), Ok(&result)), Outcome::default());
        let tool = Target::Tool("t".into());
        assert_eq!(
            outcome_of(Some(&tool), Ok(&result)).error_type.as_deref(),
            Some("_OTHER")
        );
    }
}
