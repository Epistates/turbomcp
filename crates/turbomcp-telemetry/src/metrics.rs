//! [`MetricsLayer`] — a [`tower::Layer`] recording the MCP semantic
//! conventions' `mcp.server.operation.duration` histogram for each request
//! and notification, plus an in-flight counter, and the
//! `mcp.client.operation.duration` histogram for each request and
//! notification the server sends its client (sampling, elicitation, roots,
//! log messages, progress, list changes) through the request's connection.
//!
//! Like [`TraceContextLayer`](crate::TraceContextLayer) it is transport-
//! agnostic (it sees `JsonRpcMessage`) and composes around a dispatcher as
//! shared RPC middleware; stack the two together for traces *and* metrics.
//! Instruments are read from the global [`opentelemetry`] meter provider, so
//! the same OTLP pipeline (`otlp` feature, or any host-installed provider)
//! exports them.
//!
//! ## Attributes, and why their cardinality is bounded
//!
//! Each measurement carries `mcp.method.name`, `mcp.protocol.version`,
//! `gen_ai.operation.name = execute_tool` on tool calls, the call's
//! `gen_ai.tool.name` / `gen_ai.prompt.name`, and, when they apply,
//! `error.type` and `rpc.status_code`. The method comes off the wire,
//! so it is one of the spec's names (or one registered with
//! [`MetricsLayer::with_methods`]) or `_OTHER`; the version is a supported
//! revision or `other`. A tool or prompt name is recorded only when the server
//! answered for it (the call didn't fail with `-32601`/`-32602`, and wasn't
//! abandoned or failed before an answer), so it is bounded by the server's
//! own catalogue rather than by what callers invent. Resource
//! URIs (opt-in in the conventions) and identity are never labels: unbounded,
//! and identity is PII.

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use opentelemetry::metrics::{Histogram, UpDownCounter};
use opentelemetry::{KeyValue, global};
use pin_project_lite::pin_project;
use tower::{Layer, Service};
use turbomcp_core::{JsonRpcMessage, McpRequest};

use crate::semconv::{self, DURATION_BOUNDARIES, Outcome, Target};

/// The instruments, built once and shared (cheap clones — the OTel handles are
/// `Arc`-backed).
#[derive(Clone)]
struct Instruments {
    duration: Histogram<f64>,
    /// What the server sends its client, as its sender sees it.
    sent: Histogram<f64>,
    in_flight: UpDownCounter<i64>,
    session_duration: Histogram<f64>,
}

impl Instruments {
    fn from_meter(meter: &opentelemetry::metrics::Meter) -> Self {
        Self {
            duration: meter
                .f64_histogram("mcp.server.operation.duration")
                .with_description(
                    "Duration of an MCP request or notification as observed by the receiver, \
                     from receipt until the result or acknowledgement is sent.",
                )
                .with_unit("s")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            sent: meter
                .f64_histogram("mcp.client.operation.duration")
                .with_description(
                    "Duration of an MCP request as observed by the sender, from sending it \
                     until its response is received.",
                )
                .with_unit("s")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            // The conventions define no in-flight instrument, hence the vendor
            // prefix.
            in_flight: meter
                .i64_up_down_counter("turbomcp.server.active_operations")
                .with_description("MCP requests in flight.")
                .with_unit("{operation}")
                .build(),
            session_duration: meter
                .f64_histogram("mcp.server.session.duration")
                .with_description("The duration of the MCP session as observed on the MCP server.")
                .with_unit("s")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
        }
    }

    fn new() -> Self {
        Self::from_meter(&global::meter("turbomcp"))
    }
}

/// A [`tower::Layer`] recording per-request OpenTelemetry metrics. Compose it
/// around a dispatcher like any shared RPC middleware (typically alongside
/// [`TraceContextLayer`](crate::TraceContextLayer)).
#[derive(Clone)]
pub struct MetricsLayer {
    instruments: Arc<Instruments>,
    extra_methods: Arc<[String]>,
}

impl MetricsLayer {
    /// Build the layer, reading instruments from the global meter provider.
    #[must_use]
    pub fn new() -> Self {
        Self {
            instruments: Arc::new(Instruments::new()),
            extra_methods: Arc::from([]),
        }
    }

    /// Build the layer against a specific [`Meter`](opentelemetry::metrics::Meter)
    /// rather than the global meter provider.
    #[must_use]
    pub fn with_meter(meter: &opentelemetry::metrics::Meter) -> Self {
        Self {
            instruments: Arc::new(Instruments::from_meter(meter)),
            extra_methods: Arc::from([]),
        }
    }

    /// Label these methods by name too, alongside the spec's own: an
    /// extension's methods, say. Anything outside the set is `_OTHER`.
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

impl Default for MetricsLayer {
    fn default() -> Self {
        Self::new()
    }
}

/// `mcp.server.session.duration`, for each stateful session that ends,
/// labelled with `mcp.protocol.version`, the `network.protocol.name` of the
/// connection that opened it, and `error.type = connection_lost` when its
/// connection failed under it: register the layer with
/// `ServerBuilder::with_session_observer` as well as composing it.
///
/// ```
/// use std::sync::Arc;
/// use turbomcp_server::{IntoServerBuilder, McpServerCore};
/// use turbomcp_telemetry::MetricsLayer;
///
/// # fn observe(server: impl McpServerCore) {
/// let metrics = MetricsLayer::new();
/// let observed = server.into_server()
///     .with_session_observer(Arc::new(metrics.clone()))
///     .layer(metrics);
/// # }
/// ```
impl turbomcp_service::SessionObserver for MetricsLayer {
    fn session_ended(&self, session: &turbomcp_service::EndedSession<'_>) {
        let mut labels = vec![KeyValue::new(
            semconv::MCP_PROTOCOL_VERSION,
            semconv::version_label(session.protocol_version),
        )];
        if let Some(name) = session.network_protocol_name {
            labels.push(KeyValue::new(
                semconv::NETWORK_PROTOCOL_NAME,
                name.to_owned(),
            ));
        }
        // "If and only if session ends with an error": a client's `DELETE`,
        // its closing the connection, and idling out are how sessions end;
        // a connection that failed under it is the error.
        if session.reason == turbomcp_service::SessionEndReason::Failed {
            labels.push(KeyValue::new(semconv::ERROR_TYPE, "connection_lost"));
        }
        self.instruments
            .session_duration
            .record(session.duration.as_secs_f64(), &labels);
    }
}

impl std::fmt::Debug for MetricsLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetricsLayer")
    }
}

impl<S> Layer<S> for MetricsLayer {
    type Service = Metrics<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Metrics {
            inner,
            instruments: Arc::clone(&self.instruments),
            extra_methods: Arc::clone(&self.extra_methods),
            sender: crate::outbound::Sender::measured(
                self.instruments.sent.clone(),
                Arc::clone(&self.extra_methods),
            ),
        }
    }
}

/// The service produced by [`MetricsLayer`].
#[derive(Clone)]
pub struct Metrics<S> {
    inner: S,
    instruments: Arc<Instruments>,
    extra_methods: Arc<[String]>,
    /// Measures what the server sends the client while it handles a request.
    sender: Arc<crate::outbound::Sender>,
}

impl<S> core::fmt::Debug for Metrics<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

/// What a measurement is labelled with before the outcome is known.
struct Pending {
    /// `mcp.method.name` and `mcp.protocol.version`: also the in-flight
    /// counter's labels.
    base: Vec<KeyValue>,
    target: Option<Target>,
    /// No answer at all means it was cancelled (see [`Outcome::of_for`]).
    expects_response: bool,
    /// Set by the server once it found the request's tool: a failed call
    /// names its tool on a label only then.
    found: Option<turbomcp_service::spi::TargetFound>,
}

impl<S, E> Service<McpRequest> for Metrics<S>
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>, Error = E>,
{
    type Response = Option<JsonRpcMessage>;
    type Error = E;
    type Future = MetricsFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: McpRequest) -> Self::Future {
        self.sender.watch(&mut req);
        // Requests and notifications are operations ("MCP request or
        // notification duration"); a response answers one of ours.
        let pending = match req.message.method() {
            Some(method) => {
                let mut base = vec![KeyValue::new(
                    semconv::MCP_METHOD_NAME,
                    semconv::method_label(method, &self.extra_methods).into_owned(),
                )];
                if let Some(version) = semconv::protocol_version(&req.message) {
                    base.push(KeyValue::new(semconv::MCP_PROTOCOL_VERSION, version));
                }
                if let Some(network) = req.extensions.get::<turbomcp_service::NetworkFacts>() {
                    base.extend(semconv::network_labels(network));
                }
                let target = Target::of(&req.message);
                let found = matches!(target, Some(Target::Tool(_) | Target::Prompt(_)))
                    .then(|| semconv::target_found(&mut req.extensions));
                Some(Pending {
                    base,
                    target,
                    expects_response: semconv::expects_response(&req.message),
                    found,
                })
            }
            None => None,
        };
        let inner = self.inner.call(req);
        if let Some(pending) = &pending {
            self.instruments.in_flight.add(1, &pending.base);
        }
        MetricsFuture {
            inner,
            instruments: Arc::clone(&self.instruments),
            pending,
            start: Instant::now(),
        }
    }
}

pin_project! {
    /// Times the inner future and records the measurement exactly once: on
    /// completion, or, if the future is dropped mid-flight (client
    /// disconnect, timeout layer), on drop as `error.type = cancelled`.
    /// Either way the in-flight counter is decremented, so it cannot drift
    /// under cancellation.
    pub struct MetricsFuture<F> {
        #[pin]
        inner: F,
        instruments: Arc<Instruments>,
        // `None` for non-request messages (unmeasured), and taken once recorded.
        pending: Option<Pending>,
        start: Instant,
    }

    impl<F> PinnedDrop for MetricsFuture<F> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if let Some(pending) = this.pending.take() {
                record(this.instruments, pending, &Outcome::unanswered("cancelled"), *this.start);
            }
        }
    }
}

/// Record one finished (or abandoned) request.
fn record(instruments: &Instruments, pending: Pending, outcome: &Outcome, start: Instant) {
    let elapsed = start.elapsed().as_secs_f64();
    instruments.in_flight.add(-1, &pending.base);
    let mut labels = pending.base;
    if let Some(target) = &pending.target {
        let named = outcome.names(target, pending.found.as_ref());
        match target {
            Target::Tool(name) => {
                labels.push(KeyValue::new(
                    semconv::GEN_AI_OPERATION_NAME,
                    "execute_tool",
                ));
                if named {
                    labels.push(KeyValue::new(semconv::GEN_AI_TOOL_NAME, name.clone()));
                }
            }
            Target::Prompt(name) if named => {
                labels.push(KeyValue::new(semconv::GEN_AI_PROMPT_NAME, name.clone()));
            }
            _ => {}
        }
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
    instruments.duration.record(elapsed, &labels);
}

impl<F, E> Future for MetricsFuture<F>
where
    F: Future<Output = Result<Option<JsonRpcMessage>, E>>,
{
    type Output = Result<Option<JsonRpcMessage>, E>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let result = std::task::ready!(this.inner.poll(cx));
        if let Some(pending) = this.pending.take() {
            let is_tool = matches!(pending.target, Some(Target::Tool(_)));
            let outcome = Outcome::of_for(&result, is_tool, pending.expects_response);
            record(this.instruments, pending, &outcome, *this.start);
        }
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::task::Poll;

    use serde_json::json;
    use tower::ServiceExt;
    use turbomcp_core::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, ProtocolVersion};

    #[derive(Clone)]
    struct Inner {
        fail: bool,
    }

    impl Service<McpRequest> for Inner {
        type Response = Option<JsonRpcMessage>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let req = request.message;
            let reply = match req {
                JsonRpcMessage::Request(r) if self.fail => Some(
                    JsonRpcResponse::error(
                        r.id,
                        JsonRpcError {
                            code: turbomcp_core::codes::SERVER_ERROR,
                            message: "boom".into(),
                            data: None,
                        },
                    )
                    .into(),
                ),
                JsonRpcMessage::Request(r) => {
                    Some(JsonRpcResponse::success(r.id, json!({})).into())
                }
                _ => None,
            };
            std::future::ready(Ok(reply))
        }
    }

    #[tokio::test]
    async fn records_ok_and_error_without_panicking() {
        // Without a global meter provider installed, the instruments are no-ops;
        // the layer must still pass requests through cleanly (metrics are
        // best-effort observability, never load-bearing).
        let ok = MetricsLayer::new().layer(Inner { fail: false });
        let req: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } })),
        )
        .into();
        let resp = ok.oneshot(req.into()).await.unwrap();
        assert!(matches!(resp, Some(JsonRpcMessage::Response(_))));

        let err = MetricsLayer::new().layer(Inner { fail: true });
        let req: JsonRpcMessage = JsonRpcRequest::new(2, "tools/call", None).into();
        let resp = err.oneshot(req.into()).await.unwrap();
        let Some(JsonRpcMessage::Response(r)) = resp else {
            panic!("expected response")
        };
        assert!(r.error.is_some());
    }

    /// A method off the wire is a label only if it is one we know, or the
    /// series count is whatever a caller wants it to be.
    #[test]
    fn unknown_methods_share_one_label() {
        use crate::semconv::method_label;
        assert_eq!(method_label("tools/call", &[]), "tools/call");
        assert_eq!(method_label("x/made-up-1", &[]), "_OTHER");
        let extra = vec!["acme/export".to_owned()];
        assert_eq!(method_label("acme/export", &extra), "acme/export");
    }

    #[test]
    fn every_supported_revision_is_labelled_by_name() {
        for version in ProtocolVersion::SUPPORTED {
            let req: JsonRpcMessage = JsonRpcRequest::new(
                1,
                "ping",
                Some(json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": version.as_str() } })),
            )
            .into();
            assert_eq!(semconv::protocol_version(&req), Some(version.as_str()));
        }
        let odd: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "ping",
            Some(json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "1999-01-01" } })),
        )
        .into();
        assert_eq!(semconv::protocol_version(&odd), Some("other"));
    }

    #[test]
    fn version_label_reads_meta() {
        let draft: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } })),
        )
        .into();
        assert_eq!(semconv::protocol_version(&draft), Some("2026-07-28"));

        let bare: JsonRpcMessage = JsonRpcRequest::new(1, "ping", None).into();
        assert_eq!(semconv::protocol_version(&bare), None);
    }

    /// An inner service whose future never resolves — the stand-in for a
    /// handler abandoned mid-flight (client disconnect, timeout layer).
    #[derive(Clone)]
    struct Never;

    impl Service<McpRequest> for Never {
        type Response = Option<JsonRpcMessage>;
        type Error = Infallible;
        type Future = std::future::Pending<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: McpRequest) -> Self::Future {
            std::future::pending()
        }
    }

    /// Total of every `name` sum data point whose attributes include all of
    /// `want`, in the latest exported snapshot (cumulative temporality). The
    /// filter keys on this test's unique method label, so concurrent tests
    /// recording through the same global provider can't interfere.
    fn sum_with(
        finished: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        name: &str,
        want: &[(&str, &str)],
    ) -> i128 {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        let mut total: i128 = 0;
        let Some(snapshot) = finished.last() else {
            return 0;
        };
        for scope in snapshot.scope_metrics() {
            for metric in scope.metrics() {
                if metric.name() != name {
                    continue;
                }
                match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        for dp in sum.data_points() {
                            if attrs_match(dp.attributes(), want) {
                                total += i128::from(dp.value());
                            }
                        }
                    }
                    AggregatedMetrics::I64(MetricData::Sum(sum)) => {
                        for dp in sum.data_points() {
                            if attrs_match(dp.attributes(), want) {
                                total += i128::from(dp.value());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        total
    }

    /// Total count of every `name` histogram data point whose attributes
    /// include all of `want`.
    fn histogram_count_with(
        finished: &[opentelemetry_sdk::metrics::data::ResourceMetrics],
        name: &str,
        want: &[(&str, &str)],
    ) -> u64 {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        let Some(snapshot) = finished.last() else {
            return 0;
        };
        snapshot
            .scope_metrics()
            .flat_map(|scope| scope.metrics())
            .filter(|m| m.name() == name)
            .map(|m| match m.data() {
                AggregatedMetrics::F64(MetricData::Histogram(h)) => h
                    .data_points()
                    .filter(|dp| attrs_match(dp.attributes(), want))
                    .map(|dp| dp.count())
                    .sum(),
                _ => 0,
            })
            .sum()
    }

    fn attrs_match<'a>(attrs: impl Iterator<Item = &'a KeyValue>, want: &[(&str, &str)]) -> bool {
        let attrs: Vec<&KeyValue> = attrs.collect();
        want.iter().all(|(k, v)| {
            attrs
                .iter()
                .any(|kv| kv.key.as_str() == *k && kv.value.as_str() == *v)
        })
    }

    #[tokio::test]
    async fn dropped_mid_flight_request_is_cancelled_and_frees_the_gauge() {
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        global::set_meter_provider(provider.clone());

        // Instruments bind to the (now SDK-backed) global provider at layer
        // construction.
        let mut svc = MetricsLayer::new()
            .with_methods(["drop-probe"])
            .layer(Never);
        let req: JsonRpcMessage = JsonRpcRequest::new(1, "drop-probe", None).into();
        let fut = svc.call(req.into()); // in-flight +1
        drop(fut); // abandoned before completion

        provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();

        assert_eq!(
            histogram_count_with(
                &finished,
                "mcp.server.operation.duration",
                &[
                    ("mcp.method.name", "drop-probe"),
                    ("error.type", "cancelled")
                ],
            ),
            1,
            "an abandoned request counts once, as cancelled"
        );
        assert_eq!(
            sum_with(
                &finished,
                "turbomcp.server.active_operations",
                &[("mcp.method.name", "drop-probe")],
            ),
            0,
            "the in-flight gauge returns to zero — no drift under cancellation"
        );

        // The duration histogram buckets in seconds, not the SDK's
        // millisecond-scale defaults.
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        let snapshot = finished.last().expect("a snapshot");
        let bounds: Vec<f64> = snapshot
            .scope_metrics()
            .flat_map(|scope| scope.metrics())
            .filter(|m| m.name() == "mcp.server.operation.duration")
            .find_map(|m| match m.data() {
                AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                    h.data_points().next().map(|dp| dp.bounds().collect())
                }
                _ => None,
            })
            .expect("a duration data point");
        assert_eq!(bounds, DURATION_BOUNDARIES.to_vec());
    }

    /// An inner service that answers nothing, as the dispatcher does for a
    /// request its client cancelled with `notifications/cancelled`.
    #[derive(Clone)]
    struct Silent;

    impl Service<McpRequest> for Silent {
        type Response = Option<JsonRpcMessage>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: McpRequest) -> Self::Future {
            std::future::ready(Ok(None))
        }
    }

    /// A request the server never answered was cancelled, not a success,
    /// and the name its client sent stays off the labels: a client could
    /// otherwise call made-up tools and cancel each one to mint a series per
    /// name. `subscriptions/listen` answers nothing as a matter of course
    /// (its acknowledgement goes through the connection's writer).
    #[tokio::test]
    async fn an_unanswered_request_is_cancelled_and_keeps_its_name_off_the_labels() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let mut svc = MetricsLayer::with_meter(&provider.meter("test")).layer(Silent);
        let call: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "made-up-4f1c", "arguments": {} })),
        )
        .into();
        let listen: JsonRpcMessage =
            JsonRpcRequest::new(2, "subscriptions/listen", Some(json!({}))).into();
        svc.ready().await.unwrap().call(call.into()).await.unwrap();
        svc.ready()
            .await
            .unwrap()
            .call(listen.into())
            .await
            .unwrap();

        provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();
        let duration = "mcp.server.operation.duration";
        assert_eq!(
            histogram_count_with(&finished, duration, &[("gen_ai.tool.name", "made-up-4f1c")]),
            0,
            "a cancelled call's tool name is no label"
        );
        assert_eq!(
            histogram_count_with(
                &finished,
                duration,
                &[
                    ("mcp.method.name", "tools/call"),
                    ("error.type", "cancelled")
                ]
            ),
            1,
            "an unanswered call counts as cancelled"
        );
        assert_eq!(
            histogram_count_with(
                &finished,
                duration,
                &[
                    ("mcp.method.name", "subscriptions/listen"),
                    ("error.type", "cancelled")
                ]
            ),
            0,
            "a listen answers nothing when it works"
        );
    }

    /// An inner service that answers every request `-32603`, as a lookup
    /// that failed does (an upstream down behind the gateway) for any name,
    /// made up or not.
    #[derive(Clone)]
    struct LookupFails;

    impl Service<McpRequest> for LookupFails {
        type Response = Option<JsonRpcMessage>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            let JsonRpcMessage::Request(r) = request.message else {
                return std::future::ready(Ok(None));
            };
            let error = JsonRpcError {
                code: turbomcp_core::codes::INTERNAL_ERROR,
                message: "the upstream is down".into(),
                data: None,
            };
            std::future::ready(Ok(Some(JsonRpcResponse::error(r.id, error).into())))
        }
    }

    /// A `-32603` doesn't say the name was ever checked: the lookup itself
    /// can fail that way for any name. So a tool's name reaches a label on
    /// an error only once the server found the tool.
    #[tokio::test]
    async fn a_name_nobody_resolved_stays_off_the_labels_on_an_internal_error() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let mut svc = MetricsLayer::with_meter(&provider.meter("test")).layer(LookupFails);
        let call: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "made-up-9b2e", "arguments": {} })),
        )
        .into();
        svc.ready().await.unwrap().call(call.into()).await.unwrap();

        let get: JsonRpcMessage = JsonRpcRequest::new(
            2,
            "prompts/get",
            Some(json!({ "name": "made-up-prompt-3c1a" })),
        )
        .into();
        svc.ready().await.unwrap().call(get.into()).await.unwrap();

        provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();
        assert_eq!(
            histogram_count_with(
                &finished,
                "mcp.server.operation.duration",
                &[("gen_ai.tool.name", "made-up-9b2e")]
            ),
            0,
            "a name nobody resolved is no label"
        );
        assert_eq!(
            histogram_count_with(
                &finished,
                "mcp.server.operation.duration",
                &[("gen_ai.prompt.name", "made-up-prompt-3c1a")]
            ),
            0,
            "nor is a prompt's, which nothing looks up first"
        );
    }

    /// Answers `-32603` after marking the request's tool found, as the
    /// dispatcher does for a tool it found whose call then failed.
    #[derive(Clone)]
    struct FoundThenFails;

    impl Service<McpRequest> for FoundThenFails {
        type Response = Option<JsonRpcMessage>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: McpRequest) -> Self::Future {
            if let Some(found) = request
                .extensions
                .get::<turbomcp_service::spi::TargetFound>()
            {
                found.set();
            }
            LookupFails.call(request)
        }
    }

    /// A tool the server found keeps its name on the label when its call
    /// fails with `-32603`: that's the failure worth telling apart by tool.
    #[tokio::test]
    async fn a_tool_the_server_found_is_named_when_its_call_fails() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let mut svc = MetricsLayer::with_meter(&provider.meter("test")).layer(FoundThenFails);
        let call: JsonRpcMessage = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "real-tool", "arguments": {} })),
        )
        .into();
        svc.ready().await.unwrap().call(call.into()).await.unwrap();

        provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();
        assert_eq!(
            histogram_count_with(
                &finished,
                "mcp.server.operation.duration",
                &[("gen_ai.tool.name", "real-tool"), ("error.type", "-32603")]
            ),
            1
        );
    }

    /// Every instrument says what it counts or measures: the durations in
    /// seconds, the in-flight count in operations (UCUM's `{operation}`).
    #[tokio::test]
    async fn every_instrument_has_its_unit() {
        use opentelemetry::metrics::MeterProvider as _;
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        };

        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let mut svc =
            MetricsLayer::with_meter(&provider.meter("test")).layer(Inner { fail: false });
        let ping: JsonRpcMessage = JsonRpcRequest::new(1, "ping", None).into();
        svc.ready().await.unwrap().call(ping.into()).await.unwrap();

        provider.force_flush().unwrap();
        let finished = exporter.get_finished_metrics().unwrap();
        let units: std::collections::HashMap<String, String> = finished
            .last()
            .expect("a snapshot")
            .scope_metrics()
            .flat_map(|scope| scope.metrics())
            .map(|m| (m.name().to_owned(), m.unit().to_owned()))
            .collect();
        assert_eq!(units["mcp.server.operation.duration"], "s");
        assert_eq!(units["turbomcp.server.active_operations"], "{operation}");
    }

    #[test]
    fn composes_as_mcp_service() {
        fn assert_mcp_service<S: turbomcp_service::McpService>(_: &S) {}
        #[derive(Clone)]
        struct Dispatcher;
        impl Service<McpRequest> for Dispatcher {
            type Response = Option<JsonRpcMessage>;
            type Error = turbomcp_service::ProtocolError;
            type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, _: McpRequest) -> Self::Future {
                std::future::ready(Ok(None))
            }
        }
        assert_mcp_service(&MetricsLayer::new().layer(Dispatcher));
    }
}
