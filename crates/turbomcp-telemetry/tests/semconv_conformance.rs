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

    client.list_tools(None).await.expect("list tools");
    client.call_tool("works", Map::new()).await.expect("works");
    let failed = client.call_tool("fails", Map::new()).await.expect("fails");
    assert!(failed.is_error);
    client
        .call_tool("missing", Map::new())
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
        .get_prompt("greet", BTreeMap::new())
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
    let mut problems = Vec::new();

    let client_span = conventions.span("mcp.client");
    let server_span = conventions.span("mcp.server");
    let mut kinds = BTreeSet::new();
    for span in &spans {
        let allowed = match span.span_kind {
            SpanKind::Client => &client_span,
            SpanKind::Server => &server_span,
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
    assert_eq!(kinds.len(), 2, "both ends traced: {spans:#?}");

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
    for expected in [
        "mcp.client.operation.duration",
        "mcp.server.operation.duration",
        "mcp.client.session.duration",
        "mcp.server.session.duration",
    ] {
        assert!(measured.contains(expected), "no {expected}: {measured:?}");
    }

    problems.sort();
    problems.dedup();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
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
