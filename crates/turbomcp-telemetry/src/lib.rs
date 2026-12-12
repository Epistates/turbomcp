//! # turbomcp-telemetry
//!
//! OpenTelemetry observability for TurboMCP v4: a transport-agnostic
//! [`TraceContextLayer`] that continues the caller's W3C distributed trace
//! (propagated over MCP `_meta`, SEP-414) and records **PII-safe** identity
//! attributes on each request span, plus an optional turnkey OTLP export
//! pipeline (feature `otlp`).
//!
//! ## Compose the layer
//!
//! [`TraceContextLayer`] is a [`tower::Layer`] over `Service<McpRequest>`,
//! so it wraps a dispatcher like any shared RPC middleware and works identically
//! under stdio, HTTP, and WS:
//!
//! ```
//! # fn trace(dispatcher: impl Sized) {
//! use tower::Layer;
//! use turbomcp_telemetry::TraceContextLayer;
//!
//! let traced = TraceContextLayer::new().layer(dispatcher);
//! // serve `traced` over any transport.
//! # }
//! ```
//!
//! ## Names
//!
//! Spans and metrics follow the OpenTelemetry MCP semantic conventions
//! (`docs/gen-ai/mcp.md` in `open-telemetry/semantic-conventions-genai`,
//! development status): spans named `{mcp.method.name} {target}`, attributes
//! such as `mcp.method.name`, `mcp.protocol.version`, `gen_ai.tool.name` and
//! `error.type`, the network attributes the transport reports
//! (`network.transport`, `network.protocol.*`, `client.address` on a server,
//! `server.address` on a client), and the `mcp.{server,client}.operation.duration`
//! and `mcp.{server,client}.session.duration` histograms, so dashboards built
//! for the conventions work unmodified. The server's session histogram needs
//! the layer registered as a session observer too:
//!
//! ```
//! use std::sync::Arc;
//! use turbomcp_server::{IntoServerBuilder, McpServerCore};
//! use turbomcp_telemetry::MetricsLayer;
//!
//! # fn observe(server: impl McpServerCore) {
//! let metrics = MetricsLayer::new();
//! let observed = server.into_server()
//!     .with_session_observer(Arc::new(metrics.clone()))
//!     .layer(metrics);
//! # }
//! ```
//!
//! ## Redaction
//!
//! By default a span records the caller's subject, its IP address (in
//! `turbomcp.client.address_hash`, not `client.address`) and the session id
//! as keyed hashes (HMAC-SHA256 under a [`RedactionKey`], random
//! per process unless you share one), and the claim *keys* only, never claim
//! values. An unkeyed hash
//! of an email is reversible with a dictionary by anyone who can read the
//! trace backend; a keyed one isn't. Opt into raw subjects and addresses
//! with [`SpanPolicy::unredacted`].
//!
//! ## Export
//!
#![cfg_attr(
    feature = "otlp",
    doc = "With the `otlp` feature, [`init_otlp`] builds an OTLP exporter (HTTP/protobuf",
    doc = "by default, or gRPC with [`OtlpProtocol::Grpc`] or"
)]
#![cfg_attr(
    not(feature = "otlp"),
    doc = "With the `otlp` feature, `init_otlp` builds an OTLP exporter (HTTP/protobuf",
    doc = "by default, or gRPC with `OtlpProtocol::Grpc` or"
)]
//! `OTEL_EXPORTER_OTLP_PROTOCOL=grpc`) and installs a `tracing`
//! subscriber that exports the layer's spans and metrics. Without it,
//! the spans flow to whatever `tracing` subscriber the host installs.
#![forbid(unsafe_code)]
// docs.rs builds with `--cfg docsrs` on nightly so every feature-gated item
// renders with the feature that unlocks it.
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

mod combined;
mod layer;
mod metrics;
mod outbound;
mod propagation;
mod semconv;

pub use combined::{TelemetryLayer, TelemetryService};
pub use layer::{TraceContextLayer, TraceContextService};
pub use metrics::{Metrics, MetricsLayer};
pub use propagation::{
    extract as extract_context, extract_with_baggage as extract_context_with_baggage,
    inject as inject_context, inject_with_baggage as inject_context_with_baggage, w3c_propagator,
};
pub use semconv::RedactionKey;

/// The OpenTelemetry API these layers record through. Build providers from
/// it (or pin your own dependency to the same version): a second copy of
/// `opentelemetry` has its own global providers, and spans and measurements
/// recorded through this one would go to a no-op provider without an error.
pub use opentelemetry;
/// The OpenTelemetry SDK these layers are tested against: providers,
/// exporters, readers.
pub use opentelemetry_sdk;
/// The bridge from `tracing` spans, which [`TraceContextLayer`] opens, to
/// OpenTelemetry spans.
pub use tracing_opentelemetry;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
mod client;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub use client::ClientTelemetry;

#[cfg(any(feature = "otlp-grpc", feature = "otlp-http"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "otlp-grpc", feature = "otlp-http"))))]
mod otlp;
#[cfg(any(feature = "otlp-grpc", feature = "otlp-http"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "otlp-grpc", feature = "otlp-http"))))]
pub use otlp::{OtlpConfig, OtlpProtocol, TelemetryGuard, init_otlp, init_otlp_providers};

/// How [`TraceContextLayer`] handles an inbound `traceparent` from a caller's
/// `_meta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ParentPolicy {
    /// Adopt the caller's `traceparent` as the server span's parent and link
    /// any ambient span (default; follows the OTel MCP semantic conventions).
    #[default]
    Trust,
    /// Start a new root trace (or stay under the ambient span) and record the
    /// caller's `traceparent` as a span link only — recommended for
    /// public-facing servers exposed to untrusted clients.
    LinkOnly,
    /// Ignore inbound `traceparent` completely.
    Ignore,
}

/// How [`TraceContextLayer`] records `mcp.resource.uri` on a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ResourceUriPolicy {
    /// Strip userinfo, query parameters, and fragments while keeping scheme,
    /// host, and path (default).
    #[default]
    Sanitized,
    /// Record the URI as a keyed HMAC hash under [`SpanPolicy::key`].
    Redacted,
    /// Record the raw URI verbatim (bounded by `MAX_URI_BYTES`).
    Raw,
}

/// How [`TraceContextLayer`] records the caller's identity and request metadata
/// on a span.
///
/// The default is PII-safe: keyed-hash subject/address/session, claim keys
/// only, sanitized resource URIs, and baggage neither read from callers nor
/// sent to servers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SpanPolicy {
    /// Record the subject as a keyed hash rather than the raw value (default
    /// `true`).
    pub redact_subject: bool,
    /// Record the set of claim *keys* (never values) on the span (default
    /// `true`).
    pub record_claim_keys: bool,
    /// Record the client's IP as a keyed hash in
    /// `turbomcp.client.address_hash`, leaving `client.address` and
    /// `client.port` out (default `true`). An IP address is personal data
    /// under GDPR, like the subject.
    pub redact_client_address: bool,
    /// How `mcp.resource.uri` is recorded on spans (default:
    /// [`ResourceUriPolicy::Sanitized`]).
    pub resource_uri: ResourceUriPolicy,
    /// Whether to extract W3C `baggage` from untrusted client `_meta` (default
    /// `false`, preventing untrusted peers from injecting arbitrary baggage
    /// entries into downstream spans/requests).
    pub extract_baggage: bool,
    /// Whether `ClientTelemetry` (feature `client`) sends the current
    /// baggage in each request's `_meta` beside the trace context (default
    /// `false`: entries set upstream, a tenant or a user id, are not for
    /// every server a client talks to).
    pub inject_baggage: bool,
    /// Whether to record `otel.status_description` from JSON-RPC error messages
    /// on spans (default `false` to avoid leaking sensitive payloads or
    /// internal error strings to trace backends).
    pub record_error_descriptions: bool,
    /// How inbound `traceparent` in `_meta` is attached to server spans
    /// (default: [`ParentPolicy::Trust`]).
    pub parent_policy: ParentPolicy,
    /// The key subjects and session ids are hashed under (default: random per
    /// process).
    pub key: RedactionKey,
}

impl Default for SpanPolicy {
    fn default() -> Self {
        Self {
            redact_subject: true,
            record_claim_keys: true,
            redact_client_address: true,
            resource_uri: ResourceUriPolicy::Sanitized,
            extract_baggage: false,
            inject_baggage: false,
            record_error_descriptions: false,
            parent_policy: ParentPolicy::Trust,
            key: RedactionKey::per_process(),
        }
    }
}

impl SpanPolicy {
    /// Record the raw subject and client address (no hashing). Use only where
    /// neither is considered PII in your telemetry backend. Claim values are
    /// still never recorded, and the session id is still hashed (it is a
    /// secret).
    #[must_use]
    pub fn unredacted() -> Self {
        Self {
            redact_subject: false,
            redact_client_address: false,
            ..Self::default()
        }
    }

    /// Hash under `key`, so the same subject or session hashes alike across
    /// every process sharing it.
    #[must_use]
    pub fn with_redaction_key(mut self, key: RedactionKey) -> Self {
        self.key = key;
        self
    }

    /// Control how `mcp.resource.uri` is recorded on server spans.
    #[must_use]
    pub fn with_resource_uri_policy(mut self, policy: ResourceUriPolicy) -> Self {
        self.resource_uri = policy;
        self
    }

    /// Enable or disable extracting W3C `baggage` from incoming `_meta`.
    #[must_use]
    pub fn with_baggage_extraction(mut self, allow: bool) -> Self {
        self.extract_baggage = allow;
        self
    }

    /// Enable or disable sending the current baggage in outgoing requests'
    /// `_meta` (client side). Turn it on only toward servers you trust with
    /// what upstream services put there.
    #[must_use]
    pub fn with_baggage_injection(mut self, allow: bool) -> Self {
        self.inject_baggage = allow;
        self
    }

    /// Enable or disable recording error messages in `otel.status_description`.
    #[must_use]
    pub fn with_error_descriptions(mut self, record: bool) -> Self {
        self.record_error_descriptions = record;
        self
    }

    /// Control how inbound `traceparent` contexts are attached to server spans.
    #[must_use]
    pub fn with_parent_policy(mut self, policy: ParentPolicy) -> Self {
        self.parent_policy = policy;
        self
    }
}

/// Fuzzing entry points for untrusted telemetry inputs (`_meta` propagation,
/// resource URI sanitization, target extraction, and status-code bucketing).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    use serde_json::{Map, Value};

    use crate::{RedactionKey, propagation, semconv};

    pub fn propagation_and_semconv(
        meta: &Map<String, Value>,
        method: &str,
        uri: &str,
        code: i32,
        key_bytes: [u8; 32],
    ) {
        let cx_with_baggage = propagation::extract_with_options(meta, true);
        let cx_without_baggage = propagation::extract_with_options(meta, false);
        let mut out = Map::new();
        propagation::inject(&cx_with_baggage, &mut out);
        propagation::inject_with_baggage(&cx_with_baggage, &mut out);
        propagation::inject(&cx_without_baggage, &mut out);

        let sanitized = semconv::sanitize_uri(uri);
        let key = RedactionKey::new(key_bytes);
        let _ = key.redact("uri", &sanitized);
        let _ = semconv::status_code_label(code);
        let _ = semconv::Target::from_parts(method, Some(meta));
    }
}

/// Errors from installing the OTLP pipeline (features `otlp` / `otlp-grpc` / `otlp-http`).
#[cfg(any(feature = "otlp-grpc", feature = "otlp-http"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "otlp-grpc", feature = "otlp-http"))))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TelemetryError {
    /// The OTLP exporter could not be built.
    #[error("otlp exporter build failed: {0}")]
    Exporter(String),
    /// A global `tracing` subscriber was already installed.
    #[error("subscriber init failed: {0}")]
    Subscriber(String),
}
