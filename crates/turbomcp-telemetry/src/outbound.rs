//! What one side of a connection sends: the `mcp.client` span and the
//! `mcp.client.operation.duration` measurement for each request and
//! notification, the client's own or a server's to its client. "It's
//! reported by the MCP client when it initiates the request or notification
//! or by the MCP server when server initiates the operation."

use std::sync::Arc;
use std::time::Instant;

use opentelemetry::KeyValue;
use opentelemetry::metrics::Histogram;
use serde_json::{Map, Value};
use tracing::field::Empty;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use turbomcp_core::{McpError, McpErrorKind, McpRequest, ProtocolVersion};
use turbomcp_service::spi::SessionStreams;
use turbomcp_service::{NetworkFacts, OutboundRequest, Peer, PeerObserver, PeerScope};

use crate::propagation;
use crate::semconv::{self, Outcome, Target};

/// What an outgoing operation records, and where.
pub(crate) struct Recorded {
    /// Whether it gets a span (and its trace context goes in `_meta`).
    pub(crate) traced: bool,
    /// Whether the span carries the peer's address as `server.address`:
    /// only when the peer is a server.
    pub(crate) server_address: bool,
    /// The histogram it is measured in, if any.
    pub(crate) duration: Option<Histogram<f64>>,
    /// Whether the measurement carries `server.address` too.
    pub(crate) server_address_on_metrics: bool,
}

/// Start watching `request` on its way out.
pub(crate) fn start(
    request: &OutboundRequest<'_>,
    extra_methods: &[String],
    policy: &crate::SpanPolicy,
    recorded: Recorded,
) -> OperationScope {
    let method = semconv::method_label(request.method, extra_methods);
    let target = Target::from_parts(request.method, request.params);
    let span = if recorded.traced {
        let name = match target.as_ref().and_then(Target::span_suffix) {
            Some(suffix) => format!("{method} {suffix}"),
            None => method.to_string(),
        };
        tracing::info_span!(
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
        )
    } else {
        tracing::Span::none()
    };
    let span_enabled = !span.is_disabled();
    if span_enabled && let Some(id) = request.id {
        span.record(semconv::JSONRPC_REQUEST_ID, semconv::request_id(id));
    }
    let mut base = if recorded.duration.is_some() {
        vec![KeyValue::new(
            semconv::MCP_METHOD_NAME,
            method.clone().into_owned(),
        )]
    } else {
        Vec::new()
    };
    if let Some(network) = request.network {
        if span_enabled {
            for label in peer_labels(network, recorded.server_address) {
                match &label.value {
                    opentelemetry::Value::I64(port) => span.record(label.key.as_str(), *port),
                    value => span.record(label.key.as_str(), value.as_str().as_ref()),
                };
            }
        }
        if recorded.duration.is_some() {
            base.extend(peer_labels(
                network,
                recorded.server_address && recorded.server_address_on_metrics,
            ));
        }
    }
    if let Some(version) = request.protocol_version {
        let version = semconv::version_label(version);
        if span_enabled {
            span.record(semconv::MCP_PROTOCOL_VERSION, version);
        }
        if recorded.duration.is_some() {
            base.push(KeyValue::new(semconv::MCP_PROTOCOL_VERSION, version));
        }
    }
    if span_enabled {
        match &target {
            Some(Target::Tool(name)) => {
                span.record(semconv::GEN_AI_TOOL_NAME, name.as_str());
                span.record(semconv::GEN_AI_OPERATION_NAME, "execute_tool");
            }
            Some(Target::Prompt(name)) => {
                span.record(semconv::GEN_AI_PROMPT_NAME, name.as_str());
            }
            Some(Target::Resource(uri)) => match policy.resource_uri {
                crate::ResourceUriPolicy::Sanitized => {
                    let sanitized = semconv::sanitize_uri(uri);
                    span.record(semconv::MCP_RESOURCE_URI, sanitized.as_ref());
                }
                crate::ResourceUriPolicy::Redacted => {
                    span.record(semconv::MCP_RESOURCE_URI, policy.key.redact("uri", uri));
                }
                crate::ResourceUriPolicy::Raw => {
                    span.record(semconv::MCP_RESOURCE_URI, uri.as_str());
                }
            },
            None => {}
        }
    }
    // "Instrumentations SHOULD propagate context ... by injecting it into
    // the MCP request `params._meta`": this span's, so the peer's span is
    // its child.
    let mut meta = Map::new();
    if recorded.traced {
        if policy.inject_baggage {
            propagation::inject_with_baggage(&span.context(), &mut meta);
        } else {
            propagation::inject(&span.context(), &mut meta);
        }
    }
    OperationScope::new(
        span,
        meta,
        base,
        target,
        recorded.duration,
        policy.record_error_descriptions,
    )
}

/// The network labels and optionally the peer's address as the server's.
fn peer_labels(network: &NetworkFacts, include_peer: bool) -> Vec<KeyValue> {
    let mut labels = semconv::network_labels(network);
    labels.extend(server_labels(network, include_peer));
    labels
}

/// The server's address and port, when `include` and the transport knows
/// them.
pub(crate) fn server_labels(network: &NetworkFacts, include: bool) -> Vec<KeyValue> {
    let mut labels = Vec::new();
    if include && let Some(address) = &network.peer_address {
        labels.push(KeyValue::new(semconv::SERVER_ADDRESS, address.clone()));
        if let Some(port) = network.peer_port {
            labels.push(KeyValue::new(semconv::SERVER_PORT, i64::from(port)));
        }
    }
    labels
}

/// One observed operation: a request or notification sent, or one received
/// from the peer. It records how it ended on its span and in its histogram,
/// and an operation dropped before it ended as `cancelled`.
pub(crate) struct OperationScope {
    pub(crate) span: tracing::Span,
    pub(crate) meta: Map<String, Value>,
    base: Vec<KeyValue>,
    pub(crate) target: Option<Target>,
    duration: Option<Histogram<f64>>,
    start: Instant,
    record_error_descriptions: bool,
    finished: bool,
}

impl OperationScope {
    pub(crate) fn new(
        span: tracing::Span,
        meta: Map<String, Value>,
        base: Vec<KeyValue>,
        target: Option<Target>,
        duration: Option<Histogram<f64>>,
        record_error_descriptions: bool,
    ) -> Self {
        Self {
            span,
            meta,
            base,
            target,
            duration,
            start: Instant::now(),
            record_error_descriptions,
            finished: false,
        }
    }

    pub(crate) fn record(&mut self, outcome: &Outcome) {
        self.finished = true;
        if !self.span.is_disabled() {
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
        }
        let Some(duration) = &self.duration else {
            return;
        };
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
        duration.record(self.start.elapsed().as_secs_f64(), &labels);
    }
}

impl Drop for OperationScope {
    fn drop(&mut self) {
        if !self.finished {
            self.record(&Outcome::unanswered("cancelled"));
        }
    }
}

/// How an operation the server sent its client ended, classified as a
/// sender classifies it: every JSON-RPC error the client answered is an
/// error, and so is no answer at all.
fn sent_outcome(target: Option<&Target>, outcome: Result<&Value, &McpError>) -> Outcome {
    let error = match outcome {
        Ok(value) if matches!(target, Some(Target::Tool(_))) => return Outcome::result(value),
        Ok(_) => return Outcome::default(),
        Err(error) => error,
    };
    let mut outcome = match error.kind() {
        McpErrorKind::Rpc { code } => return Outcome::client_rpc_error(*code, error.message()),
        McpErrorKind::Timeout => Outcome::unanswered("timeout"),
        McpErrorKind::Transport => Outcome::unanswered("connection_lost"),
        _ => {
            return Outcome::client_rpc_error(
                error.jsonrpc_code(&ProtocolVersion::LATEST),
                &error.to_string(),
            );
        }
    };
    outcome.message = Some(
        turbomcp_core::budget::shortened(&error.to_string(), semconv::MAX_STATUS_DESCRIPTION)
            .into_owned(),
    );
    outcome
}

impl PeerScope for OperationScope {
    fn meta(&self) -> Map<String, Value> {
        self.meta.clone()
    }

    fn finish(mut self: Box<Self>, outcome: Result<&Value, &McpError>) {
        let outcome = sent_outcome(self.target.as_ref(), outcome);
        self.record(&outcome);
    }
}

/// Watches what a server sends its client, for one of the server layers:
/// the span ([`TraceContextLayer`](crate::TraceContextLayer)) or the
/// measurement ([`MetricsLayer`](crate::MetricsLayer)).
pub(crate) struct Sender {
    extra_methods: Arc<[String]>,
    policy: crate::SpanPolicy,
    traced: bool,
    duration: Option<Histogram<f64>>,
}

impl core::fmt::Debug for Sender {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Sender")
            .field("traced", &self.traced)
            .field("measured", &self.duration.is_some())
            .finish_non_exhaustive()
    }
}

impl Sender {
    /// The `mcp.client` span, with trace context for the client's span.
    pub(crate) fn traced(policy: crate::SpanPolicy, extra_methods: Arc<[String]>) -> Arc<Self> {
        Arc::new(Self {
            extra_methods,
            policy,
            traced: true,
            duration: None,
        })
    }

    /// The `mcp.client.operation.duration` measurement.
    pub(crate) fn measured(duration: Histogram<f64>, extra_methods: Arc<[String]>) -> Arc<Self> {
        Arc::new(Self {
            extra_methods,
            policy: crate::SpanPolicy::default(),
            traced: false,
            duration: Some(duration),
        })
    }

    /// Have the handles in `req`'s facts that reach its client (its
    /// connection, and its session's streams) report to this.
    pub(crate) fn watch(self: &Arc<Self>, req: &mut McpRequest) {
        let network = req.extensions.get::<NetworkFacts>().cloned();
        let version = semconv::declared_version(&req.message);
        let observer: Arc<dyn PeerObserver> = self.clone();
        if let Some(peer) = req.extensions.get::<Peer>().cloned() {
            req.extensions.insert(peer.observed_by(
                Arc::clone(&observer),
                network.clone(),
                version.clone(),
            ));
        }
        if let Some(streams) = req.extensions.get::<SessionStreams>().cloned() {
            req.extensions
                .insert(streams.observed_by(observer, network, version));
        }
    }
}

impl PeerObserver for Sender {
    fn start(&self, request: &OutboundRequest<'_>) -> Box<dyn PeerScope> {
        // The peer is the client: its address is no `server.address`.
        Box::new(start(
            request,
            &self.extra_methods,
            &self.policy,
            Recorded {
                traced: self.traced,
                server_address: false,
                duration: self.duration.clone(),
                server_address_on_metrics: false,
            },
        ))
    }
}
