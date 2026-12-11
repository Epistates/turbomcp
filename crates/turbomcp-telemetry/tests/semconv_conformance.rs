//! What this crate emits conforms to the OpenTelemetry MCP semantic
//! conventions at the commit the justfile pins (`semconv_ref`), as read from
//! the convention's own models, vendored under `tests/fixtures/semconv/mcp`
//! by `just semconv-sync`.
//!
//! A real client and server exchange the common requests, both instrumented,
//! and every span and measurement they produce is checked against the models:
//! each attribute is one the convention lists for that span or metric (or is
//! in this crate's own `turbomcp.` namespace), each `mcp.*` metric is one the
//! convention defines, with its unit and its bucket boundaries. When the
//! convention moves, bumping the pin makes this test say what drifted.
#![cfg(feature = "client")]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Meter, MeterProvider as _};
use opentelemetry::trace::{SpanKind, TracerProvider as _};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use serde_json::{Map, Value, json};
use tokio::io::{BufReader, split};
use tracing_subscriber::layer::SubscriberExt;
use turbomcp_client::{ClientBuilder, ConnectMode};
use turbomcp_core::codec::DefaultCodec;
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpError,
    McpRequest, McpResult,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, GetPromptContext, IntoServerBuilder, ListPromptsContext, ListResourcesContext,
    ListToolsContext, McpServerCore, MethodRouter, ReadResourceContext, WithPrompts, WithResources,
    WithTools,
};
use turbomcp_service::io::LineTransport;
use turbomcp_service::{NetworkFacts, Transport, TransportCapabilities};
use turbomcp_telemetry::{ClientTelemetry, SpanPolicy, TelemetryLayer};

/// The prefix for attributes and metrics the convention doesn't define.
const OWN_NAMESPACE: &str = "turbomcp.";

/// The convention's models: `common`, `metrics`, `registry` and `spans`.
struct Conventions {
    models: Vec<Value>,
}

/// One metric as the convention defines it.
struct MetricModel {
    unit: String,
    boundaries: Vec<f64>,
    attributes: BTreeSet<String>,
}

impl Conventions {
    fn load() -> Self {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/semconv/mcp");
        let models = ["common", "metrics", "registry", "spans"]
            .iter()
            .map(|name| {
                let path = format!("{dir}/{name}.yaml");
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("{path}: {e} (run `just semconv-sync`)"));
                serde_saphyr::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
            })
            .collect();
        Self { models }
    }

    /// Every entry of the top-level list `key` across the models.
    fn all(&self, key: &str) -> impl Iterator<Item = &Value> {
        self.models
            .iter()
            .filter_map(move |m| m.get(key).and_then(Value::as_array))
            .flatten()
    }

    /// The attribute keys an `attributes` list names, its `ref_group`s
    /// resolved.
    fn resolve(&self, attributes: &Value, into: &mut BTreeSet<String>) {
        for entry in attributes.as_array().into_iter().flatten() {
            if let Some(key) = entry.get("ref").and_then(Value::as_str) {
                into.insert(key.to_owned());
            } else if let Some(group) = entry.get("ref_group").and_then(Value::as_str) {
                let found = self
                    .all("attribute_groups")
                    .find(|g| g.get("id").and_then(Value::as_str) == Some(group))
                    .unwrap_or_else(|| panic!("no attribute group {group}"));
                self.resolve(&found["attributes"], into);
            } else {
                panic!("an attribute entry with neither `ref` nor `ref_group`: {entry}");
            }
        }
    }

    /// The attributes a span of `type` (`mcp.client`, `mcp.server`) may carry.
    fn span(&self, kind: &str) -> BTreeSet<String> {
        let span = self
            .all("spans")
            .find(|s| s.get("type").and_then(Value::as_str) == Some(kind))
            .unwrap_or_else(|| panic!("no span {kind}"));
        let mut keys = BTreeSet::new();
        self.resolve(&span["attributes"], &mut keys);
        keys
    }

    /// The methods `mcp.method.name` names.
    fn methods(&self) -> Vec<String> {
        let method = self
            .all("attributes")
            .find(|a| a.get("key").and_then(Value::as_str) == Some("mcp.method.name"))
            .expect("mcp.method.name in the registry");
        method["type"]["members"]
            .as_array()
            .expect("its members")
            .iter()
            .map(|m| m["value"].as_str().expect("a method").to_owned())
            .collect()
    }

    fn metric(&self, name: &str) -> Option<MetricModel> {
        let metric = self
            .all("metrics")
            .find(|m| m.get("name").and_then(Value::as_str) == Some(name))?;
        let mut attributes = BTreeSet::new();
        self.resolve(&metric["attributes"], &mut attributes);
        Some(MetricModel {
            unit: metric["unit"].as_str().expect("a unit").to_owned(),
            boundaries: metric["annotations"]["code_generation"]["explicit_bucket_boundaries"]
                .as_array()
                .expect("bucket boundaries")
                .iter()
                .map(|b| b.as_f64().expect("a number"))
                .collect(),
            attributes,
        })
    }
}

/// A transport that says it is Streamable HTTP over TCP from `peer`, as the
/// HTTP transports do, so the network and address attributes are exercised.
struct OverTcp<T> {
    inner: T,
    facts: NetworkFacts,
}

impl<T: Transport> Transport for OverTcp<T> {
    type Error = T::Error;

    fn capabilities(&self) -> TransportCapabilities {
        let mut capabilities = self.inner.capabilities();
        capabilities.network = Some(self.facts.clone());
        capabilities
    }

    fn invalid_frame(error: Self::Error) -> Result<turbomcp_core::InvalidFrame, Self::Error> {
        T::invalid_frame(error)
    }

    fn send(
        &mut self,
        msg: JsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.send(msg)
    }

    fn recv(&mut self) -> impl Future<Output = Result<Option<JsonRpcMessage>, Self::Error>> + Send {
        self.inner.recv()
    }

    fn close(self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

/// One tool that works and one that reports a tool error, one resource and
/// one prompt.
#[derive(Clone)]
struct Everything;

impl McpServerCore for Everything {
    fn server_info(&self) -> Implementation {
        Implementation::new("everything", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools().with_resources().with_prompts()
    }
}

impl WithTools for Everything {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let schema = json!({ "type": "object" });
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("works", schema.clone()),
            neutral::Tool::new("fails", schema),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(match params.name.as_str() {
            "works" => neutral::CallToolResult::text("done"),
            _ => neutral::CallToolResult::error("it broke"),
        })
    }
}

impl WithResources for Everything {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new("file:///notes.txt", "notes"),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        if params.uri != "file:///notes.txt" {
            return Err(McpError::resource_not_found(params.uri));
        }
        Ok(neutral::ReadResourceResult::new(vec![
            neutral::ResourceContents::text(params.uri, "remember"),
        ]))
    }
}

impl WithPrompts for Everything {
    async fn list_prompts(
        &self,
        _ctx: &ListPromptsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        Ok(neutral::ListPromptsResult::new(vec![neutral::Prompt::new(
            "greet",
        )]))
    }

    async fn get_prompt(
        &self,
        _ctx: &GetPromptContext,
        _params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        Ok(neutral::GetPromptResult::new(vec![
            neutral::PromptMessage::user(neutral::Content::text("hello")),
        ]))
    }
}

/// Every attribute key on `attributes` that `allowed` doesn't list and that
/// isn't in this crate's namespace, described for the failure message.
fn strays<'a>(
    what: &str,
    attributes: impl Iterator<Item = &'a KeyValue>,
    allowed: &BTreeSet<String>,
) -> Vec<String> {
    attributes
        .map(|kv| kv.key.as_str())
        .filter(|key| !allowed.contains(*key) && !key.starts_with(OWN_NAMESPACE))
        .map(|key| format!("{what}: `{key}` is not a convention attribute"))
        .collect()
}

/// Collects what the layers record while it lives: spans through a
/// subscriber on this thread, measurements through its own meter.
struct Capture {
    spans: InMemorySpanExporter,
    tracer: SdkTracerProvider,
    metrics: InMemoryMetricExporter,
    meters: SdkMeterProvider,
    _subscriber: tracing::subscriber::DefaultGuard,
}

impl Capture {
    fn start() -> Self {
        let spans = InMemorySpanExporter::default();
        let tracer = SdkTracerProvider::builder()
            .with_simple_exporter(spans.clone())
            .build();
        // Only what the layers record: none of tracing-opentelemetry's own
        // attributes (source location, thread, timings), which the
        // subscriber decides.
        let otel = tracing_opentelemetry::layer()
            .with_tracer(tracer.tracer("conformance"))
            .with_location(false)
            .with_threads(false)
            .with_target(false)
            .with_level(false)
            .with_tracked_inactivity(false);
        let subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(otel));
        let metrics = InMemoryMetricExporter::default();
        let meters = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        Self {
            spans,
            tracer,
            metrics,
            meters,
            _subscriber: subscriber,
        }
    }

    fn meter(&self) -> Meter {
        self.meters.meter("conformance")
    }

    /// Every finished span and the final metric snapshot.
    fn finish(self) -> (Vec<SpanData>, ResourceMetrics) {
        self.tracer.force_flush().unwrap();
        self.meters.force_flush().unwrap();
        let snapshot = self
            .metrics
            .get_finished_metrics()
            .unwrap()
            .pop()
            .expect("a metric snapshot");
        (self.spans.get_finished_spans().unwrap(), snapshot)
    }
}

/// Runs a client and a server over a pipe that reports itself as HTTP over
/// TCP, both instrumented, through the common requests and their failures,
/// and returns every span and the final metric snapshot.
async fn exchange() -> (Vec<SpanData>, ResourceMetrics) {
    let capture = Capture::start();
    let meter = capture.meter();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let telemetry = TelemetryLayer::with_policy(SpanPolicy::unredacted()).with_meter(&meter);
    let serving = tokio::spawn(
        Everything
            .into_server()
            .with_session_observer(Arc::new(telemetry.clone()))
            .layer(telemetry)
            .serve(OverTcp {
                inner: LineTransport::new(BufReader::new(s_rd), s_wr, DefaultCodec),
                facts: NetworkFacts::http(Some("1.1")).with_peer("203.0.113.7", Some(50_123)),
            }),
    );
    let (c_rd, c_wr) = split(client_io);
    let client = ClientBuilder::new("agent", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_observer(Arc::new(
            ClientTelemetry::with_meter(&meter).with_server_address_metrics(true),
        ))
        .connect(OverTcp {
            inner: LineTransport::new(BufReader::new(c_rd), c_wr, DefaultCodec),
            facts: NetworkFacts::http(Some("1.1")).with_peer("mcp.example.com", Some(443)),
        })
        .await
        .expect("connect");

    client.list_tools().await.expect("list tools");
    client
        .call_tool("works")
        .arguments(Map::new())
        .await
        .expect("works");
    let failed = client
        .call_tool("fails")
        .arguments(Map::new())
        .await
        .expect("fails");
    assert!(failed.is_error);
    client
        .call_tool("missing")
        .arguments(Map::new())
        .await
        .expect_err("no such tool");
    client
        .read_resource("file:///notes.txt")
        .await
        .expect("read");
    client
        .read_resource("file:///missing.txt")
        .await
        .expect_err("no such resource");
    client
        .get_prompt("greet")
        .arguments(BTreeMap::new())
        .await
        .expect("prompt");
    client.ping().await.expect("ping");
    client.close().await;
    drop(client);
    serving.await.unwrap().unwrap();

    capture.finish()
}

#[tokio::test]
async fn telemetry_conforms_to_the_pinned_conventions() {
    let conventions = Conventions::load();
    let (spans, snapshot) = exchange().await;
    let (kinds, measured, problems) = check(&conventions, &spans, &snapshot);
    assert_eq!(kinds.len(), 2, "both ends traced: {spans:#?}");
    for expected in [
        "mcp.client.operation.duration",
        "mcp.server.operation.duration",
        "mcp.client.session.duration",
        "mcp.server.session.duration",
    ] {
        assert!(measured.contains(expected), "no {expected}: {measured:?}");
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Checks every span and measurement against the conventions: each
/// attribute one the convention lists for that span or metric (or under
/// `turbomcp.`), each `mcp.*` metric one it defines, with its unit and
/// buckets. Returns the span kinds seen, the metrics measured, and what
/// doesn't conform.
fn check(
    conventions: &Conventions,
    spans: &[SpanData],
    snapshot: &ResourceMetrics,
) -> (BTreeSet<String>, BTreeSet<String>, Vec<String>) {
    let mut problems = Vec::new();

    let client_span = conventions.span("mcp.client");
    let server_span = conventions.span("mcp.server");
    let mut kinds = BTreeSet::new();
    for span in spans {
        let allowed = match span.span_kind {
            SpanKind::Client => &client_span,
            SpanKind::Server => &server_span,
            // Work spans (a task's, the application's own) are outside the
            // conventions, but none of them may speak in their namespace.
            SpanKind::Internal => {
                if span.name.starts_with("mcp.") {
                    problems.push(format!(
                        "internal span `{}` takes an `mcp.` name",
                        span.name
                    ));
                }
                problems.extend(
                    span.attributes
                        .iter()
                        .filter(|kv| kv.key.as_str().starts_with("mcp."))
                        .map(|kv| format!("internal span `{}` carries `{}`", span.name, kv.key)),
                );
                continue;
            }
            ref other => {
                problems.push(format!("span `{}` is a {other:?} span", span.name));
                continue;
            }
        };
        kinds.insert(format!("{:?}", span.span_kind));
        problems.extend(strays(
            &format!("span `{}`", span.name),
            span.attributes.iter(),
            allowed,
        ));
    }

    let mut measured = BTreeSet::new();
    for metric in snapshot.scope_metrics().flat_map(|s| s.metrics()) {
        let name = metric.name();
        measured.insert(name.to_owned());
        if name.starts_with(OWN_NAMESPACE) {
            continue;
        }
        let Some(model) = conventions.metric(name) else {
            problems.push(format!("metric `{name}` is not a convention metric"));
            continue;
        };
        if metric.unit() != model.unit {
            problems.push(format!(
                "metric `{name}`: unit `{}`, the convention says `{}`",
                metric.unit(),
                model.unit
            ));
        }
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
            problems.push(format!("metric `{name}` is not an f64 histogram"));
            continue;
        };
        for point in histogram.data_points() {
            let bounds: Vec<f64> = point.bounds().collect();
            if bounds != model.boundaries {
                problems.push(format!(
                    "metric `{name}`: buckets {bounds:?}, the convention says {:?}",
                    model.boundaries
                ));
            }
            problems.extend(strays(
                &format!("metric `{name}`"),
                point.attributes(),
                &model.attributes,
            ));
        }
    }
    problems.sort();
    problems.dedup();
    (kinds, measured, problems)
}

/// The `mcp.method.name` among `attributes`.
fn method_of<'a>(mut attributes: impl Iterator<Item = &'a KeyValue>) -> Option<String> {
    attributes
        .find(|kv| kv.key.as_str() == "mcp.method.name")
        .map(|kv| kv.value.as_str().into_owned())
}

/// Answers a request with an empty result, and a notification with nothing.
#[derive(Clone)]
struct Acknowledge;

impl tower::Service<McpRequest> for Acknowledge {
    type Response = Option<JsonRpcMessage>;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: McpRequest) -> Self::Future {
        std::future::ready(Ok(match req.message {
            JsonRpcMessage::Request(r) => Some(JsonRpcResponse::success(r.id, json!({})).into()),
            _ => None,
        }))
    }
}

/// Every method the conventions name is labelled by that name on the span
/// and the operation's measurement, a notification as much as a request:
/// "MCP request or notification duration as observed on the receiver".
#[tokio::test]
async fn every_method_the_conventions_name_is_labelled_and_measured() {
    let methods = Conventions::load().methods();
    assert!(methods.len() > 20, "{methods:?}");
    let capture = Capture::start();
    let layer = TelemetryLayer::new().with_meter(&capture.meter());
    for method in &methods {
        let message: JsonRpcMessage = if method.starts_with("notifications/") {
            JsonRpcNotification::new(method.as_str(), None).into()
        } else {
            JsonRpcRequest::new(1, method.as_str(), None).into()
        };
        tower::ServiceExt::oneshot(
            tower::Layer::layer(&layer, Acknowledge),
            McpRequest::new(message),
        )
        .await
        .unwrap();
    }
    let (spans, snapshot) = capture.finish();

    let traced: BTreeSet<String> = spans
        .iter()
        .filter_map(|span| method_of(span.attributes.iter()))
        .collect();
    let measured: BTreeSet<String> = snapshot
        .scope_metrics()
        .flat_map(|scope| scope.metrics())
        .filter(|m| m.name() == "mcp.server.operation.duration")
        .flat_map(|m| match m.data() {
            AggregatedMetrics::F64(MetricData::Histogram(h)) => h
                .data_points()
                .filter_map(|dp| method_of(dp.attributes()))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    for method in &methods {
        assert!(
            traced.contains(method),
            "no span names {method}: {traced:?}"
        );
        assert!(
            measured.contains(method),
            "no measurement names {method}: {measured:?}"
        );
    }
}

/// A client that answers what a server asks of it.
struct Answers;

#[turbomcp_client::async_trait]
impl turbomcp_client::SamplingHandler for Answers {
    async fn create_message(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> turbomcp_client::ClientResult<neutral::CreateMessageResult> {
        Ok(neutral::CreateMessageResult::text("model", "ok"))
    }
}

/// A sampling handler that records the trace it ran in. Each test that
/// checks it holds its own: tests run in parallel, and another client's
/// handler, running in no trace at all, would overwrite a shared record.
#[derive(Clone, Default)]
struct SampledIn(Arc<std::sync::Mutex<Option<String>>>);

impl SampledIn {
    fn trace(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

#[turbomcp_client::async_trait]
impl turbomcp_client::SamplingHandler for SampledIn {
    async fn create_message(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> turbomcp_client::ClientResult<neutral::CreateMessageResult> {
        use opentelemetry::trace::TraceContextExt as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let context = tracing::Span::current().context();
        *self.0.lock().unwrap() = Some(context.span().span_context().trace_id().to_string());
        Ok(neutral::CreateMessageResult::text("model", "ok"))
    }
}

#[turbomcp_client::async_trait]
impl turbomcp_client::ElicitationHandler for Answers {
    async fn elicit(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> turbomcp_client::ClientResult<neutral::ElicitOutcome> {
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Decline,
            Map::new(),
        ))
    }
}

#[turbomcp_client::async_trait]
impl turbomcp_client::RootsHandler for Answers {
    async fn list_roots(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
    ) -> turbomcp_client::ClientResult<neutral::ListRootsResult> {
        Ok(neutral::ListRootsResult::default())
    }

    fn list_changed(&self) -> bool {
        true
    }
}

#[turbomcp_client::async_trait]
impl turbomcp_client::NotificationHandler for Answers {}

/// The trace the server's sampling request continues.
const SERVER_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The server→client requests the scripted server sends during a tool call,
/// and the notifications it sends after them.
const SERVER_REQUESTS: [&str; 4] = [
    "ping",
    "sampling/createMessage",
    "elicitation/create",
    "roots/list",
];
const SERVER_NOTIFICATIONS: [&str; 6] = [
    "notifications/message",
    "notifications/progress",
    "notifications/resources/updated",
    "notifications/resources/list_changed",
    "notifications/tools/list_changed",
    "notifications/prompts/list_changed",
];

/// The next frame from the client, or `None` once it hangs up.
async fn recv<T: Transport>(io: &mut T) -> Option<JsonRpcMessage> {
    io.recv().await.ok().flatten()
}

/// A `2025-11-25` server, scripted: it answers the handshake, and while
/// the client waits on `tools/call` it asks the client every request a
/// server may and sends it every notification, then answers the call.
async fn scripted_server<T: Transport>(mut io: T) {
    let Some(JsonRpcMessage::Request(init)) = recv(&mut io).await else {
        panic!("initialize first")
    };
    io.send(
        JsonRpcResponse::success(
            init.id,
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {}, "logging": {} },
                "serverInfo": { "name": "scripted", "version": "1.0.0" },
            }),
        )
        .into(),
    )
    .await
    .ok();
    let mut call = None;
    while call.is_none() {
        match recv(&mut io).await.expect("the client's call") {
            JsonRpcMessage::Request(r) if r.method == "tools/call" => call = Some(r.id),
            JsonRpcMessage::Request(r) => {
                io.send(JsonRpcResponse::success(r.id, json!({ "tools": [] })).into())
                    .await
                    .ok();
            }
            _ => {}
        }
    }
    let params = |method: &str| match method {
        "sampling/createMessage" => json!({
            "messages": [{ "role": "user", "content": { "type": "text", "text": "hi" } }],
            "maxTokens": 10,
            "_meta": { "traceparent": format!("00-{SERVER_TRACE}-00f067aa0ba902b7-01") },
        }),
        "elicitation/create" => json!({
            "message": "name?",
            "requestedSchema": { "type": "object", "properties": {} },
        }),
        "notifications/message" => json!({ "level": "info", "data": "hello" }),
        "notifications/progress" => json!({ "progressToken": "elsewhere", "progress": 1 }),
        "notifications/resources/updated" => json!({ "uri": "file:///notes.txt" }),
        _ => json!({}),
    };
    for (n, method) in SERVER_REQUESTS.iter().enumerate() {
        io.send(JsonRpcRequest::new(100 + n as i64, *method, Some(params(method))).into())
            .await
            .ok();
    }
    for method in SERVER_NOTIFICATIONS {
        io.send(JsonRpcNotification::new(method, Some(params(method))).into())
            .await
            .ok();
    }
    let mut answered = 0;
    while answered < SERVER_REQUESTS.len() {
        if let JsonRpcMessage::Response(_) = recv(&mut io).await.expect("an answer") {
            answered += 1;
        }
    }
    io.send(
        JsonRpcResponse::success(
            call.expect("the call"),
            json!({ "content": [{ "type": "text", "text": "done" }] }),
        )
        .into(),
    )
    .await
    .ok();
    // Whatever else the client says, until it hangs up.
    while recv(&mut io).await.is_some() {}
}

/// The methods named by the spans of `kind` and by `metric`'s measurements.
fn named(
    spans: &[SpanData],
    kind: &SpanKind,
    snapshot: &ResourceMetrics,
    metric: &str,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let traced = spans
        .iter()
        .filter(|span| span.span_kind == *kind)
        .filter_map(|span| method_of(span.attributes.iter()))
        .collect();
    let measured = snapshot
        .scope_metrics()
        .flat_map(|scope| scope.metrics())
        .filter(|m| m.name() == metric)
        .flat_map(|m| match m.data() {
            AggregatedMetrics::F64(MetricData::Histogram(h)) => h
                .data_points()
                .filter_map(|dp| method_of(dp.attributes()))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    (traced, measured)
}

/// A client traces and measures what it sends, notifications included, as
/// the `mcp.client` span and `mcp.client.operation.duration`, and what the
/// server sends it, requests and notifications, as the `mcp.server` span and
/// `mcp.server.operation.duration`: "reported ... by the MCP client when
/// server initiates the operation". A server request's span continues the
/// trace in its `_meta`.
#[tokio::test]
async fn a_client_traces_what_it_sends_and_what_the_server_sends_it() {
    let conventions = Conventions::load();
    let capture = Capture::start();
    let meter = capture.meter();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(scripted_server(LineTransport::new(
        BufReader::new(s_rd),
        s_wr,
        DefaultCodec,
    )));
    let (c_rd, c_wr) = split(client_io);
    let sampled_in = SampledIn::default();
    let client = ClientBuilder::new("agent", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_sampling(sampled_in.clone())
        .with_elicitation(Answers)
        .with_roots(Answers)
        .with_notifications(Answers)
        .with_observer(Arc::new(ClientTelemetry::with_meter(&meter)))
        .connect(OverTcp {
            inner: LineTransport::new(BufReader::new(c_rd), c_wr, DefaultCodec),
            facts: NetworkFacts::http(Some("1.1")).with_peer("mcp.example.com", Some(443)),
        })
        .await
        .expect("connect");
    client
        .call_tool("works")
        .arguments(Map::new())
        .await
        .expect("works");
    client.notify_roots_changed().await.expect("roots changed");
    client.close().await;
    drop(client);
    server.await.unwrap();
    let (spans, snapshot) = capture.finish();

    let (_, _, problems) = check(&conventions, &spans, &snapshot);
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let (sent, measured) = named(
        &spans,
        &SpanKind::Client,
        &snapshot,
        "mcp.client.operation.duration",
    );
    for method in [
        "initialize",
        "notifications/initialized",
        "tools/call",
        "notifications/roots/list_changed",
    ] {
        assert!(
            sent.contains(method),
            "no client span for {method}: {sent:?}"
        );
        assert!(
            measured.contains(method),
            "no client measurement for {method}: {measured:?}"
        );
    }

    let (served, measured) = named(
        &spans,
        &SpanKind::Server,
        &snapshot,
        "mcp.server.operation.duration",
    );
    for method in SERVER_REQUESTS.iter().chain(&SERVER_NOTIFICATIONS) {
        assert!(
            served.contains(*method),
            "no server span for {method}: {served:?}"
        );
        assert!(
            measured.contains(*method),
            "no server measurement for {method}: {measured:?}"
        );
    }

    let sampling = spans
        .iter()
        .find(|span| span.name == "sampling/createMessage")
        .expect("the sampling span");
    assert_eq!(
        sampling.span_context.trace_id().to_string(),
        SERVER_TRACE,
        "continues the server's trace"
    );
    assert_eq!(
        sampled_in.trace().as_deref(),
        Some(SERVER_TRACE),
        "the sampling handler runs in the span"
    );
    assert!(
        sampling
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "jsonrpc.request.id"),
        "{sampling:#?}"
    );
}

/// A server whose tool asks the client everything a server may, logging
/// and reporting progress as it goes.
#[derive(Clone)]
struct Asker;

impl McpServerCore for Asker {
    fn server_info(&self) -> Implementation {
        Implementation::new("asker", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for Asker {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "ask",
            json!({ "type": "object" }),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        ctx.log.info(json!("asking")).await;
        ctx.progress.report(0.5, Some(1.0), None).await;
        ctx.client
            .create_message(
                "sample",
                neutral::CreateMessageParams::new(
                    vec![neutral::SamplingMessage::text(neutral::Role::User, "hi")],
                    10,
                ),
            )
            .await?;
        ctx.client
            .elicit(
                "name",
                neutral::ElicitParams::new("name?", json!({ "type": "object", "properties": {} })),
            )
            .await?;
        ctx.client.list_roots("roots").await?;
        Ok(neutral::CallToolResult::text("asked"))
    }
}

/// A server traces and measures what it sends its client, requests and
/// notifications, as the `mcp.client` span and
/// `mcp.client.operation.duration`: "reported ... by the MCP server when
/// server initiates the operation". A request it sends while handling a
/// call is a child of the call's span, and carries that trace to the client.
#[tokio::test]
async fn a_server_traces_what_it_sends_its_client() {
    let conventions = Conventions::load();
    let capture = Capture::start();
    let meter = capture.meter();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let telemetry = TelemetryLayer::with_policy(SpanPolicy::unredacted()).with_meter(&meter);
    let server = Asker
        .into_server()
        .with_logging()
        .with_session_observer(Arc::new(telemetry.clone()))
        .layer(telemetry);
    let notifier = server.notifier();
    let serving = tokio::spawn(server.serve(OverTcp {
        inner: LineTransport::new(BufReader::new(s_rd), s_wr, DefaultCodec),
        facts: NetworkFacts::http(Some("1.1")).with_peer("203.0.113.7", Some(50_123)),
    }));
    let (c_rd, c_wr) = split(client_io);
    let client = ClientBuilder::new("agent", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_sampling(Answers)
        .with_elicitation(Answers)
        .with_roots(Answers)
        .with_notifications(Answers)
        .with_log_level(turbomcp_core::LogLevel::Debug)
        .connect(LineTransport::new(BufReader::new(c_rd), c_wr, DefaultCodec))
        .await
        .expect("connect");
    client
        .call_tool("ask")
        .arguments(Map::new())
        .options(&turbomcp_client::CallOptions::new().on_progress(|_| {}))
        .await
        .expect("asked");
    notifier.tools_list_changed();
    // The change goes out from a task of its own.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !capture
        .spans
        .get_finished_spans()
        .unwrap()
        .iter()
        .any(|span| span.name == "notifications/tools/list_changed")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the list change never went out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    client.close().await;
    drop(client);
    serving.await.unwrap().unwrap();
    let (spans, snapshot) = capture.finish();

    let (_, _, problems) = check(&conventions, &spans, &snapshot);
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let (sent, measured) = named(
        &spans,
        &SpanKind::Client,
        &snapshot,
        "mcp.client.operation.duration",
    );
    for method in [
        "sampling/createMessage",
        "elicitation/create",
        "roots/list",
        "notifications/message",
        "notifications/progress",
        "notifications/tools/list_changed",
    ] {
        assert!(
            sent.contains(method),
            "no server span for {method}: {sent:?}"
        );
        assert!(
            measured.contains(method),
            "no server measurement for {method}: {measured:?}"
        );
    }

    let call = spans
        .iter()
        .find(|span| span.span_kind == SpanKind::Server && span.name == "tools/call ask")
        .expect("the call's span");
    let sampling = spans
        .iter()
        .find(|span| span.name == "sampling/createMessage")
        .expect("the sampling span");
    assert_eq!(
        sampling.parent_span_id,
        call.span_context.span_id(),
        "asked while handling the call"
    );
    assert!(
        !sampling
            .attributes
            .iter()
            .any(|kv| kv.key.as_str().starts_with("server.")),
        "the client is no server: {sampling:#?}"
    );
    // Each names the revision the session negotiated.
    for span in spans
        .iter()
        .filter(|span| span.span_kind == SpanKind::Client)
    {
        assert_eq!(
            attribute(span, "mcp.protocol.version").as_deref(),
            Some("2025-11-25"),
            "{span:#?}"
        );
    }
}

/// `key`'s value on `span`, as a string.
fn attribute(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}

/// Waits until a finished span of `kind` is named `name`.
async fn finished(capture: &Capture, kind: SpanKind, name: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !capture
        .spans
        .get_finished_spans()
        .unwrap()
        .iter()
        .any(|span| span.span_kind == kind && span.name == name)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no {kind:?} span `{name}`"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A server with a tool that may run as a task and a resource clients may
/// subscribe to.
#[derive(Clone)]
struct Broadcaster;

const NOTES: &str = "file:///notes.txt";

impl McpServerCore for Broadcaster {
    fn server_info(&self) -> Implementation {
        Implementation::new("broadcaster", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools().with_resources()
    }
}

impl WithTools for Broadcaster {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("work", json!({ "type": "object" }))
                .with_task_support(neutral::TaskSupport::Optional),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("done"))
    }
}

impl WithResources for Broadcaster {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new(NOTES, "notes"),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::new(vec![
            neutral::ResourceContents::text(params.uri, "remember"),
        ]))
    }
}

/// What a server broadcasts to a `2025-11-25` session (a list change, a
/// resource update, a task's status) is traced and measured as the
/// `mcp.client` span and `mcp.client.operation.duration`, and names the
/// revision the session negotiated. A list change sent before the client's
/// next request goes out on the route `initialize` set up, which is
/// refreshed once the client says it is initialized.
#[tokio::test]
async fn a_server_traces_its_broadcasts_under_the_negotiated_revision() {
    let conventions = Conventions::load();
    let capture = Capture::start();
    let meter = capture.meter();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let telemetry = TelemetryLayer::with_policy(SpanPolicy::unredacted()).with_meter(&meter);
    let server = Broadcaster
        .into_server()
        .with_tasks()
        .with_session_observer(Arc::new(telemetry.clone()))
        .layer(telemetry);
    let notifier = server.notifier();
    let serving =
        tokio::spawn(server.serve(LineTransport::new(BufReader::new(s_rd), s_wr, DefaultCodec)));
    let (c_rd, c_wr) = split(client_io);
    let client = ClientBuilder::new("agent", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_notifications(Answers)
        .connect(LineTransport::new(BufReader::new(c_rd), c_wr, DefaultCodec))
        .await
        .expect("connect");

    // Nothing but the handshake has reached the server yet.
    finished(&capture, SpanKind::Server, "notifications/initialized").await;
    notifier.tools_list_changed();
    finished(
        &capture,
        SpanKind::Client,
        "notifications/tools/list_changed",
    )
    .await;
    client.subscribe_resource(NOTES).await.expect("subscribed");
    notifier.resource_updated(NOTES).await;
    finished(
        &capture,
        SpanKind::Client,
        "notifications/resources/updated",
    )
    .await;
    let done = client
        .call_tool("work")
        .arguments(Map::new())
        .options(&turbomcp_client::CallOptions::new().with_task(Some(60_000)))
        .await
        .expect("worked");
    assert_eq!(done.text_content().as_deref(), Some("done"));
    finished(&capture, SpanKind::Client, "notifications/tasks/status").await;
    client.close().await;
    drop(client);
    serving.await.unwrap().unwrap();
    let (spans, snapshot) = capture.finish();
    let (_, _, problems) = check(&conventions, &spans, &snapshot);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let broadcasts = [
        "notifications/tools/list_changed",
        "notifications/resources/updated",
        "notifications/tasks/status",
    ];
    let (_, measured) = named(
        &spans,
        &SpanKind::Client,
        &snapshot,
        "mcp.client.operation.duration",
    );
    for method in broadcasts {
        assert!(
            measured.contains(method),
            "no server measurement for {method}: {measured:?}"
        );
        for span in spans
            .iter()
            .filter(|span| span.span_kind == SpanKind::Client && span.name == method)
        {
            assert_eq!(
                attribute(span, "mcp.protocol.version").as_deref(),
                Some("2025-11-25"),
                "{span:#?}"
            );
        }
    }
}
