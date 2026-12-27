//! Trace context propagation over MCP `_meta`.
//!
//! MCP carries distributed-tracing context in a request's `params._meta` (the
//! `traceparent`/`tracestate`/`baggage` keys, SEP-414) rather than HTTP headers,
//! so the same propagation works across stdio, HTTP, and WS. These adapters
//! bridge an MCP `_meta` object to the OpenTelemetry `Extractor`/`Injector`
//! interfaces.
//!
//! "Instrumentations SHOULD propagate context using the configured
//! OpenTelemetry propagators", so both directions use the global one
//! (`opentelemetry::global::set_text_map_propagator`): a deployment on B3,
//! Jaeger or X-Ray propagation gets it here too. With none configured (the
//! global default propagates nothing), they fall back to the W3C pair, trace
//! context and baggage. Baggage crosses only when asked for, in either
//! direction: [`extract_with_baggage`] reads a caller's, and
//! [`inject_with_baggage`] sends ours.

use std::sync::OnceLock;

use opentelemetry::Context;
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::global;
use opentelemetry::propagation::{
    Extractor, Injector, TextMapCompositePropagator, TextMapPropagator,
};
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use serde_json::{Map, Value};

/// W3C Trace Context / Baggage length limits to prevent untrusted `_meta`
/// payloads from driving unbounded parsing or memory growth.
const MAX_TRACEPARENT_BYTES: usize = 128;
const MAX_TRACESTATE_BYTES: usize = 512;
const MAX_BAGGAGE_BYTES: usize = 8192;
const MAX_OTHER_HEADER_BYTES: usize = 1024;

fn max_bytes_for(key: &str) -> usize {
    if key.eq_ignore_ascii_case("traceparent") {
        MAX_TRACEPARENT_BYTES
    } else if key.eq_ignore_ascii_case("tracestate") {
        MAX_TRACESTATE_BYTES
    } else if key.eq_ignore_ascii_case("baggage") {
        MAX_BAGGAGE_BYTES
    } else {
        MAX_OTHER_HEADER_BYTES
    }
}

/// Adapts an MCP `_meta` object to the OTel [`Extractor`] interface (string
/// values only — the W3C keys are all strings), enforcing W3C length bounds
/// and rejecting ASCII control characters other than the tab.
struct MetaExtractor<'a> {
    meta: &'a Map<String, Value>,
    allow_baggage: bool,
}

impl Extractor for MetaExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        if !self.allow_baggage && key.eq_ignore_ascii_case("baggage") {
            return None;
        }
        let value = self.meta.get(key).and_then(Value::as_str)?;
        // A tab is whitespace W3C lists allow around their commas; any other
        // control character, a line break above all, is refused.
        if value.len() > max_bytes_for(key)
            || value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            return None;
        }
        Some(value)
    }

    fn keys(&self) -> Vec<&str> {
        self.meta
            .keys()
            .map(String::as_str)
            .filter(|k| self.allow_baggage || !k.eq_ignore_ascii_case("baggage"))
            .collect()
    }
}

/// Adapts an MCP `_meta` object to the OTel [`Injector`] interface.
struct MetaInjector<'a>(&'a mut Map<String, Value>);

impl Injector for MetaInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.to_owned(), Value::String(value));
    }
}

/// The W3C pair: trace context and baggage. What `init_otlp` installs
/// globally, and what extraction and injection use when nothing is.
#[must_use]
pub fn w3c_propagator() -> TextMapCompositePropagator {
    TextMapCompositePropagator::new(vec![
        Box::new(TraceContextPropagator::new()),
        Box::new(BaggagePropagator::new()),
    ])
}

fn default_w3c_propagator() -> &'static TextMapCompositePropagator {
    static DEFAULT: OnceLock<TextMapCompositePropagator> = OnceLock::new();
    DEFAULT.get_or_init(w3c_propagator)
}

/// Run `f` with the configured global propagator, or the cached W3C pair when
/// the global one is the default no-op (it names no fields).
fn with_propagator<T>(f: impl FnOnce(&dyn TextMapPropagator) -> T) -> T {
    let mut f = Some(f);
    let configured = global::get_text_map_propagator(|p| {
        p.fields()
            .next()
            .is_some()
            .then(|| (f.take().expect("called once"))(p))
    });
    match configured {
        Some(out) => out,
        None => (f.take().expect("not yet called"))(default_w3c_propagator()),
    }
}

/// Extract a parent [`Context`] from an MCP `_meta` object: the trace context
/// the caller propagated, skipping untrusted `baggage` by default. Use
/// [`extract_with_baggage`] when calling from a trusted internal boundary.
/// An empty or trace-context-less `_meta` yields the default (root) context.
#[must_use]
pub fn extract(meta: &Map<String, Value>) -> Context {
    extract_with_options(meta, false)
}

/// Extract a parent [`Context`] from an MCP `_meta` object, including W3C
/// `baggage` entries. Use only across trusted boundaries.
#[must_use]
pub fn extract_with_baggage(meta: &Map<String, Value>) -> Context {
    extract_with_options(meta, true)
}

/// Parent the span `span` that handles a request or notification on the
/// trace context its sender put in `meta`, as `policy` allows. "MCP server
/// instrumentation SHOULD, by default, use context extracted from MCP
/// `params._meta` as a parent for MCP server span and SHOULD link current
/// ambient context, if it's present." `set_parent` errors only when no
/// `tracing-opentelemetry` layer is installed, which leaves nothing to
/// parent.
pub(crate) fn adopt_parent(
    span: &tracing::Span,
    meta: &Map<String, Value>,
    policy: &crate::SpanPolicy,
) {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    if policy.parent_policy == crate::ParentPolicy::Ignore || meta.is_empty() {
        return;
    }
    let parent = extract_with_options(meta, policy.extract_baggage);
    if !parent.span().span_context().is_valid() {
        return;
    }
    match policy.parent_policy {
        crate::ParentPolicy::Trust => {
            let current = tracing::Span::current();
            let ambient = (!current.is_disabled()).then(|| {
                let cx = current.context();
                cx.span().span_context().clone()
            });
            let _ = span.set_parent(parent);
            if let Some(ambient) = ambient.filter(opentelemetry::trace::SpanContext::is_valid) {
                span.add_link(ambient);
            }
        }
        crate::ParentPolicy::LinkOnly => {
            span.add_link(parent.span().span_context().clone());
        }
        crate::ParentPolicy::Ignore => {}
    }
}

/// Extract a parent [`Context`] from `_meta`, optionally skipping untrusted
/// `baggage` entries.
pub(crate) fn extract_with_options(meta: &Map<String, Value>, allow_baggage: bool) -> Context {
    let extractor = MetaExtractor {
        meta,
        allow_baggage,
    };
    with_propagator(|p| p.extract(&extractor))
}

/// Inject the trace context from `cx` into an MCP `_meta` object, so the
/// request it goes out on continues the trace. Baggage stays behind, under
/// every propagator: entries set upstream (a tenant, a user id) are not for
/// every server a client talks to. Use [`inject_with_baggage`] toward
/// servers you trust with them.
pub fn inject(cx: &Context, meta: &mut Map<String, Value>) {
    if cx.baggage().is_empty() {
        inject_with_baggage(cx, meta);
    } else {
        inject_with_baggage(&cx.with_cleared_baggage(), meta);
    }
}

/// Inject the trace context and the baggage from `cx` into an MCP `_meta`
/// object. Baggage set upstream (a tenant or user id) then reaches the
/// server, so use it only toward servers you trust with it.
pub fn inject_with_baggage(cx: &Context, meta: &mut Map<String, Value>) {
    let mut injector = MetaInjector(meta);
    with_propagator(|p| p.inject_context(cx, &mut injector));
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TraceContextExt;
    use serde_json::json;

    #[test]
    fn extracts_traceparent_into_parent_context() {
        // A valid W3C traceparent: version-traceid-spanid-flags.
        let mut meta = Map::new();
        meta.insert(
            "traceparent".into(),
            json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        let cx = extract(&meta);
        let span = cx.span();
        let sc = span.span_context();
        assert!(sc.is_valid());
        assert_eq!(
            format!("{:032x}", sc.trace_id()),
            "0af7651916cd43dd8448eb211c80319c"
        );
    }

    #[test]
    fn a_tab_in_tracestate_is_allowed_and_a_line_break_is_not() {
        let with = |tracestate: &str| {
            let mut meta = Map::new();
            meta.insert(
                "traceparent".into(),
                json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
            );
            meta.insert("tracestate".into(), json!(tracestate));
            let cx = extract(&meta);
            cx.span()
                .span_context()
                .trace_state()
                .get("b")
                .map(str::to_owned)
        };
        // W3C's list syntax allows a space or a tab around each comma.
        assert_eq!(with("a=1,\tb=2").as_deref(), Some("2"));
        assert_eq!(with("a=1,\r\nb=2"), None);
    }

    /// Baggage set upstream (a tenant, a user id) goes to every server a
    /// client calls only when asked for: by default a request carries the
    /// trace context alone.
    #[test]
    fn baggage_is_injected_only_on_request() {
        use opentelemetry::KeyValue;
        let mut meta = Map::new();
        meta.insert(
            "traceparent".into(),
            json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        let cx = extract(&meta).with_baggage([KeyValue::new("tenant", "acme")]);

        let mut plain = Map::new();
        inject(&cx, &mut plain);
        assert!(plain.contains_key("traceparent"));
        assert!(!plain.contains_key("baggage"), "{plain:?}");

        let mut with = Map::new();
        inject_with_baggage(&cx, &mut with);
        assert!(with.contains_key("traceparent"));
        assert_eq!(with["baggage"], "tenant=acme");
    }

    #[test]
    fn empty_meta_yields_invalid_root_context() {
        let cx = extract(&Map::new());
        assert!(!cx.span().span_context().is_valid());
    }

    #[test]
    fn inject_then_extract_roundtrips_the_trace_id() {
        let mut meta = Map::new();
        meta.insert(
            "traceparent".into(),
            json!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        let cx = extract(&meta);

        let mut out = Map::new();
        inject(&cx, &mut out);
        assert!(out.contains_key("traceparent"));
        // The injected context re-extracts to the same trace id.
        let again = extract(&out);
        assert_eq!(
            again.span().span_context().trace_id(),
            cx.span().span_context().trace_id(),
        );
    }
}
