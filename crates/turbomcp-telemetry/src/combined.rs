//! Unified [`TelemetryLayer`] combining distributed tracing
//! ([`TraceContextLayer`]) and OpenTelemetry metrics ([`MetricsLayer`]) in one
//! Tower layer and [`SessionObserver`](turbomcp_service::SessionObserver).

use tower::Layer;

use crate::{Metrics, MetricsLayer, SpanPolicy, TraceContextLayer, TraceContextService};

/// A single [`tower::Layer`] that composes both [`TraceContextLayer`] and
/// [`MetricsLayer`] (and implements [`turbomcp_service::SessionObserver`]) so a
/// server gets both spans and metrics with one `.layer(TelemetryLayer::new())`.
#[derive(Debug, Clone, Default)]
pub struct TelemetryLayer {
    trace: TraceContextLayer,
    metrics: MetricsLayer,
}

impl TelemetryLayer {
    /// Build a unified telemetry layer with the default PII-safe [`SpanPolicy`]
    /// and global OpenTelemetry meter provider.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a unified telemetry layer with an explicit [`SpanPolicy`].
    #[must_use]
    pub fn with_policy(policy: SpanPolicy) -> Self {
        Self {
            trace: TraceContextLayer::with_policy(policy),
            metrics: MetricsLayer::new(),
        }
    }

    /// Build against a specific [`Meter`](opentelemetry::metrics::Meter).
    #[must_use]
    pub fn with_meter(mut self, meter: &opentelemetry::metrics::Meter) -> Self {
        self.metrics = MetricsLayer::with_meter(meter);
        self
    }

    /// Register extra extension method names for both spans and metrics.
    #[must_use]
    pub fn with_methods<I, M>(mut self, methods: I) -> Self
    where
        I: IntoIterator<Item = M>,
        M: Into<String>,
    {
        let names: Vec<String> = methods.into_iter().map(Into::into).collect();
        self.trace = self.trace.with_methods(names.clone());
        self.metrics = self.metrics.with_methods(names);
        self
    }
}

impl turbomcp_service::SessionObserver for TelemetryLayer {
    fn session_ended(&self, session: &turbomcp_service::EndedSession<'_>) {
        self.metrics.session_ended(session);
    }
}

/// The Tower service produced by [`TelemetryLayer`].
pub type TelemetryService<S> = TraceContextService<Metrics<S>>;

impl<S> Layer<S> for TelemetryLayer {
    type Service = TelemetryService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        self.trace.layer(self.metrics.layer(inner))
    }
}
