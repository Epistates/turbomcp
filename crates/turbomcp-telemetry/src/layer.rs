//! [`TraceContextLayer`] — a [`tower::Layer`] that wraps each MCP request in an
//! OpenTelemetry server span, named and attributed by the MCP semantic
//! conventions.
//!
//! It is transport-agnostic (it sees `JsonRpcMessage`, like every shared RPC
//! layer). For each request it:
//!
//! - names the span `{mcp.method.name} {target}` (`tools/call add`) once
//!   the target proves to be one the server has (the server found the tool,
//!   or answered the call), and `{mcp.method.name}` otherwise, so names a
//!   client makes up don't become operations; records `mcp.method.name`,
//!   `mcp.protocol.version`, `jsonrpc.request.id`, the target's
//!   `gen_ai.tool.name` / `gen_ai.prompt.name` / `mcp.resource.uri` whether
//!   or not it was found, and `gen_ai.operation.name = execute_tool` on tool
//!   calls;
//! - parents it to the context the caller propagated in `_meta`
//!   (`traceparent`, `tracestate`, `baggage`), linking whatever span was
//!   current when the request arrived;
//! - when the request finishes, records `rpc.status_code`,
//!   `error.type` and an `ERROR` status as the conventions classify the
//!   outcome (`-32601`, `-32602` and friends are the caller's mistakes, not
//!   failures; an `isError` tool result is `_OTHER`);
//! - records the caller's subject (`turbomcp.identity.sub`) and the session
//!   id only as keyed hashes (see [`RedactionKey`](crate::RedactionKey)),
//!   and claim *keys* (`turbomcp.identity.claims`), never their values.
//!   Attributes the conventions don't define are named under `turbomcp.`:
//!   `mcp.` is the conventions' own namespace.
//!
//! What the server sends its client through the request's connection (a
//! sampling, elicitation or roots request, a log message, progress, a list
//! change) gets a `CLIENT` span of its own, as the conventions describe for
//! an operation the server initiates, with its trace context in the
//! message's `_meta` so the client's span continues it.
//!
//! With a `tracing` subscriber carrying the `tracing-opentelemetry` layer (see
//! the `otlp` module), these spans export as OTLP.

use std::pin::Pin;
use std::task::{Context, Poll};

use opentelemetry::trace::TraceContextExt as _;
use pin_project_lite::pin_project;
use tower::{Layer, Service};
use tracing::Instrument;
use tracing::field::Empty;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use turbomcp_core::{Identity, JsonRpcMessage, McpRequest, SessionId};
use turbomcp_service::NetworkFacts;

use crate::SpanPolicy;
use crate::propagation;
use crate::semconv::{self, Outcome, Target};

/// A [`tower::Layer`] that wraps each RPC in an OpenTelemetry server span
/// following the MCP semantic conventions, continuing the caller's trace from
/// `_meta`. Compose it around a dispatcher like any shared RPC middleware.
#[derive(Debug, Clone, Default)]
pub struct TraceContextLayer {
    policy: SpanPolicy,
    extra_methods: std::sync::Arc<[String]>,
}

impl TraceContextLayer {
    /// A layer with the default (fully redacted) [`SpanPolicy`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A layer with an explicit identity-recording policy.
    #[must_use]
    pub fn with_policy(policy: SpanPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// Name these methods in `mcp.method.name` too, alongside the spec's own
    /// (an extension's methods, say). Anything else is `_OTHER`.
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

impl<S> Layer<S> for TraceContextLayer {
    type Service = TraceContextService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TraceContextService {
            inner,
            policy: self.policy.clone(),
            extra_methods: std::sync::Arc::clone(&self.extra_methods),
            sender: crate::outbound::Sender::traced(
                self.policy.clone(),
                std::sync::Arc::clone(&self.extra_methods),
            ),
        }
    }
}

/// The service produced by [`TraceContextLayer`].
#[derive(Debug, Clone)]
pub struct TraceContextService<S> {
    inner: S,
    policy: SpanPolicy,
    extra_methods: std::sync::Arc<[String]>,
    /// Traces what the server sends the client while it handles a request.
    sender: std::sync::Arc<crate::outbound::Sender>,
}

impl<S, E> Service<McpRequest> for TraceContextService<S>
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>, Error = E>,
{
    type Response = Option<JsonRpcMessage>;
    type Error = E;
    type Future = TracedFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: McpRequest) -> Self::Future {
        self.sender.watch(&mut req);
        let target = Target::of(&req.message);
        let expects_response = semconv::expects_response(&req.message);
        let (span, named) = self.make_span(&req, target.as_ref());
        let found = (!span.is_disabled()
            && matches!(target, Some(Target::Tool(_) | Target::Prompt(_))))
        .then(|| semconv::target_found(&mut req.extensions));
        // Enter the span synchronously so work performed inside `inner.call`
        // (before the returned future is polled) inherits it too.
        let fut = {
            let _entered = span.enter();
            self.inner.call(req)
        };
        TracedFuture {
            inner: fut.instrument(span.clone()),
            span,
            target,
            found,
            named,
            expects_response,
            record_error_descriptions: self.policy.record_error_descriptions,
            finished: false,
        }
    }
}

pin_project! {
    /// Runs the request inside its span and records how it ended — including
    /// `cancelled` if the future is dropped before completing.
    pub struct TracedFuture<F> {
        #[pin]
        inner: tracing::instrument::Instrumented<F>,
        span: tracing::Span,
        target: Option<Target>,
        // The server's signal that it found the tool.
        found: Option<turbomcp_service::spi::TargetFound>,
        // The span's name with its target, for once the target is known.
        named: Option<String>,
        expects_response: bool,
        record_error_descriptions: bool,
        finished: bool,
    }

    impl<F> PinnedDrop for TracedFuture<F> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if !*this.finished {
                this.span.record(semconv::ERROR_TYPE, "cancelled");
                this.span.record("otel.status_code", "ERROR");
            }
        }
    }
}

impl<F, E> Future for TracedFuture<F>
where
    F: Future<Output = Result<Option<JsonRpcMessage>, E>>,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let result = std::task::ready!(this.inner.poll(cx));
        *this.finished = true;
        let is_tool = matches!(this.target, Some(Target::Tool(_)));
        let outcome = Outcome::of_for(&result, is_tool, *this.expects_response);
        // "Span name SHOULD follow the format `{mcp.method.name} {target}`",
        // but the name is an indexed, low-cardinality field, and the target
        // the client's until the server is known to have it.
        // It is renamed on the OpenTelemetry span itself: once a span has
        // been entered, `tracing-opentelemetry` ignores a recorded
        // `otel.name`.
        if let Some(target) = this.target.as_ref()
            && !this.span.is_disabled()
            && outcome.names(target, this.found.as_ref())
            && let Some(named) = this.named.take()
        {
            this.span.context().span().update_name(named);
        }
        if !this.span.is_disabled() {
            if let Some(code) = outcome.status_code {
                this.span.record(semconv::RPC_STATUS_CODE, code.to_string());
            }
            if let Some(error_type) = &outcome.error_type {
                this.span.record(semconv::ERROR_TYPE, error_type.as_ref());
                this.span.record("otel.status_code", "ERROR");
                if *this.record_error_descriptions
                    && let Some(message) = &outcome.message
                {
                    this.span
                        .record("otel.status_description", message.as_str());
                }
            }
        }
        Poll::Ready(result)
    }
}

impl<S> TraceContextService<S> {
    /// The request's span, named `{mcp.method.name}`, and the name it takes
    /// once its target proves to be one the server has.
    fn make_span(
        &self,
        req: &McpRequest,
        target: Option<&Target>,
    ) -> (tracing::Span, Option<String>) {
        let msg = &req.message;
        let method = msg
            .method()
            .map_or(std::borrow::Cow::Borrowed("(response)"), |m| {
                semconv::method_label(m, &self.extra_methods)
            });
        let span = tracing::info_span!(
            "mcp.server",
            otel.name = method.as_ref(),
            otel.kind = "server",
            otel.status_code = Empty,
            otel.status_description = Empty,
            "mcp.method.name" = method.as_ref(),
            "mcp.protocol.version" = Empty,
            "mcp.session.id" = Empty,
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
            "client.address" = Empty,
            "client.port" = Empty,
            turbomcp.client.address_hash = Empty,
            turbomcp.identity.sub = Empty,
            turbomcp.identity.claims = Empty,
        );
        // Fast path when no subscriber is listening: skip all formatting,
        // URI sanitization, HMAC redaction, and `_meta` propagation work.
        if span.is_disabled() {
            return (span, None);
        }
        let named = target
            .and_then(Target::span_suffix)
            .map(|suffix| format!("{method} {suffix}"));

        if let JsonRpcMessage::Request(r) = msg {
            span.record(semconv::JSONRPC_REQUEST_ID, semconv::request_id(&r.id));
        }
        if let Some(version) = semconv::protocol_version(msg) {
            span.record(semconv::MCP_PROTOCOL_VERSION, version);
        }
        match target {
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
        if let Some(network) = req.extensions.get::<NetworkFacts>() {
            span.record(semconv::NETWORK_TRANSPORT, network.transport);
            if let Some(name) = network.protocol_name {
                span.record(semconv::NETWORK_PROTOCOL_NAME, name);
            }
            if let Some(version) = network.protocol_version {
                span.record(semconv::NETWORK_PROTOCOL_VERSION, version);
            }
            if let Some(address) = &network.peer_address {
                if self.policy.redact_client_address {
                    // A digest is no address: backends parse `client.address`
                    // (geo-IP lookups, service maps), so it stays unset.
                    span.record(
                        semconv::TURBOMCP_CLIENT_ADDRESS_HASH,
                        self.policy.key.redact("ip", address),
                    );
                } else {
                    span.record(semconv::CLIENT_ADDRESS, address.as_str());
                    if let Some(port) = network.peer_port {
                        span.record(semconv::CLIENT_PORT, i64::from(port));
                    }
                }
            }
        }
        // A session id is a bearer-equivalent handle (the transports spec
        // says to treat it as a secret), so the attribute carries its keyed
        // hash: enough to group a session's requests, useless to replay.
        if let Some(session) = req.extensions.get::<SessionId>() {
            span.record(
                semconv::MCP_SESSION_ID,
                self.policy.key.redact("session", session.as_str()),
            );
        }

        if let Some(meta) = request_meta(msg) {
            propagation::adopt_parent(&span, meta, &self.policy);
        }

        if let Some(identity) = req
            .extensions
            .get::<Identity>()
            .filter(|i| i.is_authenticated())
        {
            if let Some(sub) = identity.subject() {
                if self.policy.redact_subject {
                    span.record(
                        semconv::TURBOMCP_IDENTITY_SUB,
                        self.policy.key.redact("sub", sub),
                    );
                } else {
                    span.record(semconv::TURBOMCP_IDENTITY_SUB, sub);
                }
            }
            if self.policy.record_claim_keys {
                let keys = format_claim_keys(identity.claim_keys());
                if !keys.is_empty() {
                    span.record(semconv::TURBOMCP_IDENTITY_CLAIMS, keys.as_str());
                }
            }
        }

        (span, named)
    }
}

/// Format up to 32 claim keys as a comma-separated list bounded to 512 bytes,
/// never leaving a trailing comma when truncated.
fn format_claim_keys<'a>(claim_keys: impl IntoIterator<Item = &'a str>) -> String {
    let mut keys = String::new();
    for (idx, k) in claim_keys.into_iter().take(32).enumerate() {
        let sep = usize::from(idx > 0);
        if keys.len().saturating_add(sep).saturating_add(k.len()) > 512 {
            break;
        }
        if idx > 0 {
            keys.push(',');
        }
        keys.push_str(k);
    }
    keys
}

/// The `params._meta` object of a request/notification, if present.
fn request_meta(req: &JsonRpcMessage) -> Option<&serde_json::Map<String, serde_json::Value>> {
    let params = match req {
        JsonRpcMessage::Request(r) => r.params.as_ref(),
        JsonRpcMessage::Notification(n) => n.params.as_ref(),
        JsonRpcMessage::Response(_) => None,
    };
    params
        .and_then(|p| p.get("_meta"))
        .and_then(serde_json::Value::as_object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::task::Poll;

    use serde_json::json;
    use tower::ServiceExt;
    use turbomcp_core::{JsonRpcRequest, JsonRpcResponse};

    /// Inner service: succeeds, echoing the method.
    #[derive(Clone)]
    struct Inner;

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
                JsonRpcMessage::Request(r) => {
                    Some(JsonRpcResponse::success(r.id, json!({})).into())
                }
                _ => None,
            };
            std::future::ready(Ok(reply))
        }
    }

    fn request_with_meta(meta: serde_json::Value) -> JsonRpcMessage {
        JsonRpcRequest::new(1, "tools/call", Some(json!({ "_meta": meta }))).into()
    }

    #[tokio::test]
    async fn passes_request_through_and_returns_response() {
        let svc = TraceContextLayer::new().layer(Inner);
        let req = request_with_meta(json!({
            "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        }));
        let alice = Identity::bearer(
            "alice",
            json!({ "scope": "read" }).as_object().unwrap().clone(),
        );
        let resp = svc.oneshot(McpRequest::new(req).with(alice)).await.unwrap();
        assert!(matches!(resp, Some(JsonRpcMessage::Response(_))));
    }

    #[tokio::test]
    async fn handles_request_without_meta() {
        let svc = TraceContextLayer::new().layer(Inner);
        let req: JsonRpcMessage = JsonRpcRequest::new(1, "ping", None).into();
        let resp = svc.oneshot(req.into()).await.unwrap();
        assert!(matches!(resp, Some(JsonRpcMessage::Response(_))));
    }

    #[test]
    fn composes_as_mcp_service() {
        // The layer over a ProtocolError service is still an McpService.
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
        assert_mcp_service(&TraceContextLayer::new().layer(Dispatcher));
    }

    #[test]
    fn format_claim_keys_never_leaves_trailing_comma_when_truncated() {
        let long_a = "a".repeat(300);
        let long_b = "b".repeat(300);
        let out = format_claim_keys([long_a.as_str(), long_b.as_str()]);
        assert_eq!(out, long_a);
        assert!(!out.ends_with(','));
    }
}
