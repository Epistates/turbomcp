//! Exported spans follow the OpenTelemetry MCP semantic conventions: the
//! name carries the tool or prompt, the attributes are the conventions'
//! names, and the outcome is classified as they say.

use std::convert::Infallible;
use std::task::{Context as TaskContext, Poll};

use opentelemetry::trace::{Status, TracerProvider as _};
use opentelemetry::{KeyValue, Value as OtelValue};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use serde_json::{Value, json};
use tower::{Layer as TowerLayer, Service, ServiceExt};
use tracing_subscriber::layer::SubscriberExt;
use turbomcp_core::{
    JsonRpcError, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpRequest, SessionId, codes,
};
use turbomcp_service::spi::TargetFound;
use turbomcp_telemetry::{MetricsLayer, TelemetryLayer, TraceContextLayer};

/// Answers with whatever it was built with.
#[derive(Clone)]
enum Answer {
    Result(Value),
    Fail(i32),
    /// Finds the tool, as the dispatcher marks it, then fails with this code.
    FoundThenFail(i32),
    /// Nothing, as the dispatcher answers a request its client cancelled.
    Nothing,
}

impl Service<McpRequest> for Answer {
    type Response = Option<JsonRpcMessage>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: McpRequest) -> Self::Future {
        if matches!(self, Answer::FoundThenFail(_))
            && let Some(found) = req.extensions.get::<TargetFound>()
        {
            found.set();
        }
        let JsonRpcMessage::Request(r) = req.message else {
            return std::future::ready(Ok(None));
        };
        let reply = match self {
            Answer::Nothing => return std::future::ready(Ok(None)),
            Answer::Result(v) => JsonRpcResponse::success(r.id, v.clone()),
            Answer::Fail(code) | Answer::FoundThenFail(code) => JsonRpcResponse::error(
                r.id,
                JsonRpcError {
                    code: *code,
                    message: "it broke".into(),
                    data: None,
                },
            ),
        };
        std::future::ready(Ok(Some(reply.into())))
    }
}

async fn export(answer: Answer, req: McpRequest) -> SpanData {
    export_with(TraceContextLayer::new(), answer, req).await
}

async fn export_with<L>(layer: L, answer: Answer, req: McpRequest) -> SpanData
where
    L: TowerLayer<Answer>,
    L::Service: Service<McpRequest, Response = Option<JsonRpcMessage>, Error = Infallible>,
{
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let otel = tracing_opentelemetry::layer().with_tracer(provider.tracer("test"));
    let subscriber = tracing_subscriber::registry().with(otel);
    let _guard = tracing::subscriber::set_default(subscriber);
    layer.layer(answer).oneshot(req).await.unwrap();
    provider.force_flush().unwrap();
    exporter
        .get_finished_spans()
        .unwrap()
        .pop()
        .expect("a span")
}

fn attr<'a>(span: &'a SpanData, key: &str) -> Option<&'a OtelValue> {
    span.attributes
        .iter()
        .find(|kv: &&KeyValue| kv.key.as_str() == key)
        .map(|kv| &kv.value)
}

fn attr_str(span: &SpanData, key: &str) -> Option<String> {
    attr(span, key).map(|v| v.as_str().into_owned())
}

fn call(name: &str) -> McpRequest {
    McpRequest::new(JsonRpcRequest::new(
        7,
        "tools/call",
        Some(json!({
            "name": name,
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" },
        })),
    ))
}

#[tokio::test]
async fn a_tool_call_span_is_named_and_attributed_by_the_conventions() {
    let span = export(Answer::Result(json!({ "content": [] })), call("add")).await;
    assert_eq!(span.name, "tools/call add");
    assert_eq!(span.span_kind, opentelemetry::trace::SpanKind::Server);
    assert_eq!(
        attr_str(&span, "mcp.method.name").as_deref(),
        Some("tools/call")
    );
    assert_eq!(attr_str(&span, "gen_ai.tool.name").as_deref(), Some("add"));
    assert_eq!(
        attr_str(&span, "gen_ai.operation.name").as_deref(),
        Some("execute_tool")
    );
    assert_eq!(attr_str(&span, "jsonrpc.request.id").as_deref(), Some("7"));
    assert_eq!(
        attr_str(&span, "mcp.protocol.version").as_deref(),
        Some("2025-11-25")
    );
    assert!(attr(&span, "error.type").is_none());
    assert_eq!(span.status, Status::Unset);
}

/// Server errors set `ERROR` status; descriptions are withheld by default and
/// match `JSONRPCError.message` when `SpanPolicy::with_error_descriptions(true)`
/// is opted into.
#[tokio::test]
async fn a_server_error_is_an_error_with_its_message() {
    let span = export(Answer::Fail(codes::INTERNAL_ERROR), call("add")).await;
    assert_eq!(attr_str(&span, "error.type").as_deref(), Some("-32603"));
    assert_eq!(
        attr_str(&span, "rpc.status_code").as_deref(),
        Some("-32603")
    );
    assert_eq!(span.status, Status::error(""));

    let span = export_with(
        TraceContextLayer::with_policy(
            turbomcp_telemetry::SpanPolicy::default().with_error_descriptions(true),
        ),
        Answer::Fail(codes::INTERNAL_ERROR),
        call("add"),
    )
    .await;
    assert_eq!(span.status, Status::error("it broke"));
}

/// The caller's mistakes (`-32602` among them) are not errors, but the code
/// is still recorded.
#[tokio::test]
async fn invalid_params_is_not_an_error() {
    let span = export(Answer::Fail(codes::INVALID_PARAMS), call("nope")).await;
    assert!(attr(&span, "error.type").is_none());
    assert_eq!(
        attr_str(&span, "rpc.status_code").as_deref(),
        Some("-32602")
    );
    assert_eq!(span.status, Status::Unset);
}

/// "When `CallToolResult` is returned with `isError` set to `true`, this
/// attribute SHOULD be set to `_OTHER`."
#[tokio::test]
async fn a_tool_error_result_is_other() {
    let span = export(
        Answer::Result(json!({ "content": [], "isError": true })),
        call("add"),
    )
    .await;
    assert_eq!(attr_str(&span, "error.type").as_deref(), Some("_OTHER"));
    assert!(matches!(span.status, Status::Error { .. }));
}

/// A session id is a bearer-equivalent secret: the attribute carries a keyed
/// hash, never the id.
#[tokio::test]
async fn the_session_id_is_recorded_hashed() {
    let req = call("add").with(SessionId::new("super-secret-session"));
    let span = export(Answer::Result(json!({ "content": [] })), req).await;
    let session = attr_str(&span, "mcp.session.id").expect("recorded");
    assert!(session.starts_with("session:"), "{session}");
    assert!(!session.contains("super-secret"));
}

#[tokio::test]
async fn a_resource_read_records_its_uri_but_keeps_it_out_of_the_name() {
    let req = McpRequest::new(JsonRpcRequest::new(
        1,
        "resources/read",
        Some(json!({ "uri": "file:///etc/hosts" })),
    ));
    let span = export(Answer::Result(json!({ "contents": [] })), req).await;
    assert_eq!(span.name, "resources/read");
    assert_eq!(
        attr_str(&span, "mcp.resource.uri").as_deref(),
        Some("file:///etc/hosts")
    );
}

/// A request the server never answered (its client cancelled it) is a
/// cancelled span, as one dropped mid-flight is, not a success.
#[tokio::test]
async fn an_unanswered_request_is_a_cancelled_span() {
    let span = export(Answer::Nothing, call("add")).await;
    assert_eq!(attr_str(&span, "error.type").as_deref(), Some("cancelled"));
}

/// A tool name is the client's until the server finds it, and the span name
/// is an indexed, low-cardinality field: a call to a tool nobody has keeps
/// its name in `gen_ai.tool.name` only, so made-up names can't mint
/// operations.
#[tokio::test]
async fn a_tool_nobody_found_stays_out_of_the_span_name() {
    let span = export(Answer::Fail(codes::INVALID_PARAMS), call("made-up-7f3a")).await;
    assert_eq!(span.name, "tools/call");
    assert_eq!(
        attr_str(&span, "gen_ai.tool.name").as_deref(),
        Some("made-up-7f3a")
    );

    let span = export(Answer::Nothing, call("made-up-7f3a")).await;
    assert_eq!(span.name, "tools/call");
}

/// A tool the server found names the span whatever happens next, with the
/// tracing and metrics layers stacked either way round: they share the
/// server's one signal.
#[tokio::test]
async fn a_tool_the_server_found_names_the_span_when_it_fails() {
    let span = export(Answer::FoundThenFail(codes::INTERNAL_ERROR), call("add")).await;
    assert_eq!(span.name, "tools/call add");

    let span = export_with(
        TelemetryLayer::new(),
        Answer::FoundThenFail(codes::INTERNAL_ERROR),
        call("add"),
    )
    .await;
    assert_eq!(span.name, "tools/call add");

    let metrics_outside =
        tower::layer::util::Stack::new(TraceContextLayer::new(), MetricsLayer::new());
    let span = export_with(
        metrics_outside,
        Answer::FoundThenFail(codes::INTERNAL_ERROR),
        call("add"),
    )
    .await;
    assert_eq!(span.name, "tools/call add");
}

/// A prompt the server found names the span even on an internal error; an
/// unknown prompt stays out of the span name.
#[tokio::test]
async fn a_prompt_names_the_span_only_when_it_is_answered() {
    let get = |name: &str| {
        McpRequest::new(JsonRpcRequest::new(
            3,
            "prompts/get",
            Some(json!({ "name": name })),
        ))
    };
    let span = export(Answer::Result(json!({ "messages": [] })), get("greet")).await;
    assert_eq!(span.name, "prompts/get greet");
    let span = export(Answer::FoundThenFail(codes::INTERNAL_ERROR), get("greet")).await;
    assert_eq!(span.name, "prompts/get greet");
    let span = export(Answer::Fail(codes::INVALID_PARAMS), get("made-up")).await;
    assert_eq!(span.name, "prompts/get");
}

/// Client-fault codes introduced in `2026-07-28` and extensions keep their
/// `rpc.status_code` without setting `error.type` or `ERROR` span status.
#[tokio::test]
async fn client_fault_extension_codes_are_not_server_errors() {
    for code in [
        codes::HEADER_MISMATCH,
        codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
        codes::UNSUPPORTED_PROTOCOL_VERSION,
        codes::NOT_FOUND,
        codes::FORBIDDEN,
    ] {
        let span = export(Answer::Fail(code), call("add")).await;
        assert!(attr(&span, "error.type").is_none(), "{code}");
        assert_eq!(
            attr_str(&span, "rpc.status_code").as_deref(),
            Some(code.to_string().as_str())
        );
        assert_eq!(span.status, Status::Unset, "{code}");
    }
}

/// `initialize` carries its protocol version in `params.protocolVersion`,
/// which populates `mcp.protocol.version` on the span.
#[tokio::test]
async fn initialize_records_protocol_version_from_params() {
    let req = McpRequest::new(JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0.0" }
        })),
    ));
    let span = export(Answer::Result(json!({})), req).await;
    assert_eq!(
        attr_str(&span, "mcp.protocol.version").as_deref(),
        Some("2025-11-25")
    );
}
