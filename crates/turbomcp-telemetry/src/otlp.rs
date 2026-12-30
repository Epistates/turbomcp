//! OTLP export pipeline (feature `otlp`).
//!
//! A turnkey installer: build an OTLP span exporter (gRPC or HTTP/protobuf),
//! wrap it in an
//! [`SdkTracerProvider`], register it + the W3C propagator globally, and install
//! a `tracing` subscriber whose `tracing-opentelemetry` layer turns the spans
//! opened by [`TraceContextLayer`](crate::TraceContextLayer) into exported OTLP
//! traces. Call it once at startup, inside a Tokio runtime, and keep the
//! returned [`TelemetryGuard`] alive for the process lifetime (its `Drop`
//! flushes pending spans).

use opentelemetry::global;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

use crate::TelemetryError;

/// How the pipeline talks to the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OtlpProtocol {
    /// OTLP over gRPC (default port 4317).
    Grpc,
    /// OTLP over HTTP with protobuf bodies (default port 4318): what the
    /// OpenTelemetry spec makes the default, and what most managed backends
    /// and proxies accept.
    HttpProtobuf,
}

impl OtlpProtocol {
    /// The protocol `OTEL_EXPORTER_OTLP_PROTOCOL` names (`grpc`,
    /// `http/protobuf`), if it is set to one this pipeline speaks.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        match std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL")
            .ok()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "grpc" => Some(Self::Grpc),
            "http/protobuf" => Some(Self::HttpProtobuf),
            _ => None,
        }
    }
}

/// Configuration for the OTLP pipeline.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OtlpConfig {
    /// `service.name` resource attribute (how this server appears in traces).
    pub service_name: String,
    /// Collector endpoint. `None` leaves it to the exporter, which reads
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` and otherwise uses the protocol's local
    /// default (`http://localhost:4317` for gRPC, `http://localhost:4318`
    /// for HTTP).
    pub endpoint: Option<String>,
    /// The protocol. `None` reads `OTEL_EXPORTER_OTLP_PROTOCOL`, and
    /// otherwise speaks HTTP/protobuf, the OTLP specification's default, when
    /// `otlp-http` is compiled in, and gRPC when only `otlp-grpc` is.
    pub protocol: Option<OtlpProtocol>,
}

impl OtlpConfig {
    /// A config for `service_name` against the default local collector.
    #[must_use]
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            endpoint: None,
            protocol: None,
        }
    }

    /// Point at a specific collector endpoint. With
    /// [`OtlpProtocol::HttpProtobuf`] this is the base URL; the exporter
    /// appends `/v1/traces` and `/v1/metrics`.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Speak `protocol` to the collector.
    #[must_use]
    pub fn with_protocol(mut self, protocol: OtlpProtocol) -> Self {
        self.protocol = Some(protocol);
        self
    }

    fn resolved_protocol(&self) -> OtlpProtocol {
        self.protocol.or_else(OtlpProtocol::from_env).unwrap_or({
            // "The default transport SHOULD be `http/protobuf`."
            #[cfg(feature = "otlp-http")]
            {
                OtlpProtocol::HttpProtobuf
            }
            #[cfg(not(feature = "otlp-http"))]
            {
                OtlpProtocol::Grpc
            }
        })
    }
}

/// The span and metric exporters for `config`'s protocol and endpoint.
fn exporters(config: &OtlpConfig) -> Result<(SpanExporter, MetricExporter), TelemetryError> {
    let failed =
        |e: opentelemetry_otlp::ExporterBuildError| TelemetryError::Exporter(e.to_string());
    Ok(match config.resolved_protocol() {
        OtlpProtocol::Grpc => {
            #[cfg(feature = "otlp-grpc")]
            {
                use opentelemetry_otlp::WithTonicConfig;
                let mut spans = SpanExporter::builder().with_tonic();
                let mut metrics = MetricExporter::builder().with_tonic();
                if let Some(endpoint) = &config.endpoint {
                    spans = spans.with_endpoint(endpoint.clone());
                    metrics = metrics.with_endpoint(endpoint.clone());
                }
                if let Some(tls) = grpc_tls(
                    config,
                    opentelemetry_otlp::OTEL_EXPORTER_OTLP_TRACES_ENDPOINT,
                ) {
                    spans = spans.with_tls_config(tls);
                }
                if let Some(tls) = grpc_tls(
                    config,
                    opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
                ) {
                    metrics = metrics.with_tls_config(tls);
                }
                (
                    spans.build().map_err(failed)?,
                    metrics.build().map_err(failed)?,
                )
            }
            #[cfg(not(feature = "otlp-grpc"))]
            {
                let _ = failed;
                return Err(TelemetryError::Exporter(
                    "OTLP gRPC requested, but the `otlp-grpc` feature is not enabled".into(),
                ));
            }
        }
        OtlpProtocol::HttpProtobuf => {
            #[cfg(feature = "otlp-http")]
            {
                let mut spans = SpanExporter::builder()
                    .with_http()
                    .with_protocol(opentelemetry_otlp::Protocol::HttpBinary);
                let mut metrics = MetricExporter::builder()
                    .with_http()
                    .with_protocol(opentelemetry_otlp::Protocol::HttpBinary);
                // The HTTP exporters take each signal's full URL; the
                // conventional base gets the signal paths the spec defines.
                if let Some(endpoint) = &config.endpoint {
                    let base = endpoint.trim_end_matches('/');
                    spans = spans.with_endpoint(format!("{base}/v1/traces"));
                    metrics = metrics.with_endpoint(format!("{base}/v1/metrics"));
                }
                (
                    spans.build().map_err(failed)?,
                    metrics.build().map_err(failed)?,
                )
            }
            #[cfg(not(feature = "otlp-http"))]
            {
                let _ = failed;
                return Err(TelemetryError::Exporter(
                    "OTLP HTTP/protobuf requested, but the `otlp-http` feature is not enabled"
                        .into(),
                ));
            }
        }
    })
}

/// TLS for a gRPC exporter whose collector is `https`, found the way the
/// exporter resolves its endpoint: the configured one, then the signal's own
/// variable, then `OTEL_EXPORTER_OTLP_ENDPOINT`. It trusts the operating
/// system's certificate store. Without it the exporter's default TLS trusts
/// no certificate authority at all, so no collector's certificate verifies.
#[cfg(feature = "otlp-grpc")]
fn grpc_tls(
    config: &OtlpConfig,
    signal_endpoint_var: &str,
) -> Option<opentelemetry_otlp::tonic_types::transport::ClientTlsConfig> {
    let set = |value: String| Some(value).filter(|v| !v.trim().is_empty());
    let endpoint = config
        .endpoint
        .clone()
        .and_then(set)
        .or_else(|| std::env::var(signal_endpoint_var).ok().and_then(set))
        .or_else(|| {
            std::env::var(opentelemetry_otlp::OTEL_EXPORTER_OTLP_ENDPOINT)
                .ok()
                .and_then(set)
        })?;
    let uri: http::Uri = endpoint.trim().parse().ok()?;
    (uri.scheme() == Some(&http::uri::Scheme::HTTPS)).then(|| {
        opentelemetry_otlp::tonic_types::transport::ClientTlsConfig::new().with_native_roots()
    })
}

/// Keeps the tracer + meter providers alive; flushes pending spans and metrics
/// on drop. Hold it for the process lifetime.
///
/// One case can't flush on drop: OTLP over gRPC on a `current_thread` Tokio
/// runtime (`#[tokio::main(flavor = "current_thread")]`, common for stdio
/// servers). The gRPC client does its I/O on that runtime, which can't run
/// while the drop blocks it, so the drop logs a warning and skips the flush
/// instead of hanging. Shut down from a blocking task while the runtime still
/// runs, before `main` returns:
///
/// ```
/// # async fn stop(guard: turbomcp_telemetry::TelemetryGuard) -> Result<(), tokio::task::JoinError> {
/// tokio::task::spawn_blocking(move || guard.shutdown()).await?;
/// # Ok(())
/// # }
/// ```
///
/// OTLP over HTTP flushes on drop on either runtime flavor.
#[must_use = "dropping the guard shuts the exporters down and stops trace/metric export"]
pub struct TelemetryGuard {
    provider: SdkTracerProvider,
    meter_provider: SdkMeterProvider,
    protocol: OtlpProtocol,
    shut_down: bool,
}

impl core::fmt::Debug for TelemetryGuard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TelemetryGuard").finish_non_exhaustive()
    }
}

impl TelemetryGuard {
    /// The installed OpenTelemetry tracer provider, for composing a
    /// `tracing_opentelemetry` layer into an existing `tracing` subscriber.
    #[must_use]
    pub fn tracer_provider(&self) -> &SdkTracerProvider {
        &self.provider
    }

    /// The installed OpenTelemetry meter provider.
    #[must_use]
    pub fn meter_provider(&self) -> &SdkMeterProvider {
        &self.meter_provider
    }

    /// A [`tracing_opentelemetry::OpenTelemetryLayer`] wired to this guard's
    /// tracer, ready to compose into a host-managed `tracing_subscriber::Registry`.
    #[must_use]
    pub fn tracing_layer<S>(
        &self,
    ) -> tracing_opentelemetry::OpenTelemetryLayer<S, opentelemetry_sdk::trace::Tracer>
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    {
        tracing_opentelemetry::layer().with_tracer(self.provider.tracer("turbomcp"))
    }
    /// Flush pending spans and metrics immediately.
    pub fn force_flush(&self) {
        let _ = self.provider.force_flush();
        let _ = self.meter_provider.force_flush();
    }

    /// Explicitly shut down the trace and metric providers cleanly.
    pub fn shutdown(mut self) {
        self.shut_down = true;
        let _ = self.provider.shutdown();
        let _ = self.meter_provider.shutdown();
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if self.shut_down {
            return;
        }
        // The gRPC client's I/O runs on the application's runtime: on a
        // single-threaded one, a blocking `shutdown()` here would wait on
        // tasks scheduled on the very thread inside `Drop`. The HTTP client
        // runs on threads of its own.
        if self.protocol == OtlpProtocol::Grpc
            && let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread
        {
            tracing::warn!(
                "TelemetryGuard dropped on a current_thread Tokio runtime with OTLP over gRPC: \
                 pending spans and metrics were not flushed. Call \
                 `tokio::task::spawn_blocking(move || guard.shutdown()).await` before the \
                 runtime ends"
            );
            return;
        }
        // Best-effort flush; nothing actionable if the collector is already gone.
        let _ = self.provider.shutdown();
        let _ = self.meter_provider.shutdown();
    }
}

fn build_providers(config: OtlpConfig) -> Result<TelemetryGuard, TelemetryError> {
    let protocol = config.resolved_protocol();
    let (exporter, metric_exporter) = exporters(&config)?;

    let resource = Resource::builder()
        .with_service_name(config.service_name)
        .build();
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource.clone())
        .build();

    let meter_provider = SdkMeterProvider::builder()
        .with_periodic_exporter(metric_exporter)
        .with_resource(resource)
        .build();

    Ok(TelemetryGuard {
        provider,
        meter_provider,
        protocol,
        shut_down: false,
    })
}

/// Install W3C propagators only when no global propagator has been configured
/// yet, preserving any host-configured B3/Jaeger/X-Ray propagator.
fn install_propagator_if_unset() {
    let is_unset = global::get_text_map_propagator(|p| p.fields().next().is_none());
    if is_unset {
        global::set_text_map_propagator(crate::propagation::w3c_propagator());
    }
}

/// Serializes `init_otlp` so concurrent callers cannot race `has_been_set()`
/// against `try_init()`.
static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build and register the global OTLP tracer provider, meter provider, and W3C
/// propagators **without** installing a global `tracing` subscriber.
///
/// Use this when your application already manages its own `tracing_subscriber`
/// (structured JSON logging, custom filters, Sentry, etc.) and wants to attach
/// [`TelemetryGuard::tracing_layer`] to that registry instead of calling the
/// turnkey [`init_otlp`].
///
/// # Errors
/// - [`TelemetryError::Exporter`] if either OTLP exporter can't be built.
pub fn init_otlp_providers(config: OtlpConfig) -> Result<TelemetryGuard, TelemetryError> {
    let guard = build_providers(config)?;
    global::set_meter_provider(guard.meter_provider.clone());
    global::set_tracer_provider(guard.provider.clone());
    install_propagator_if_unset();
    Ok(guard)
}

/// Install the OTLP export pipeline (traces **and** metrics) and a `tracing`
/// subscriber wired to it.
///
/// Registers a global tracer provider, a global meter provider (so
/// [`MetricsLayer`](crate::MetricsLayer)'s instruments export), the W3C
/// propagators (trace context and baggage) if none are installed, and a global
/// subscriber (env-filter + fmt + the OpenTelemetry layer). Returns the
/// [`TelemetryGuard`] to hold for the process lifetime.
///
/// For applications that already installed a `tracing` subscriber, use
/// [`init_otlp_providers`] and compose [`TelemetryGuard::tracing_layer`] instead.
///
/// Call it inside the Tokio runtime the server runs on. On a
/// `current_thread` runtime with OTLP over gRPC, dropping the guard can't
/// flush: shut it down as [`TelemetryGuard`] describes.
///
/// # Errors
/// - [`TelemetryError::Exporter`] if either OTLP exporter can't be built.
/// - [`TelemetryError::Subscriber`] if a global subscriber is already installed.
pub fn init_otlp(config: OtlpConfig) -> Result<TelemetryGuard, TelemetryError> {
    let _init_guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let guard = build_providers(config)?;

    let tracer = guard.provider.tracer("turbomcp");
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let had_subscriber = tracing::dispatcher::has_been_set();
    if let Err(e) = tracing_subscriber::registry()
        .with(filter)
        // stderr, never stdout: on stdio, stdout *is* the MCP channel ("The
        // server MUST NOT write anything to its stdout that is not a valid
        // MCP message"), and one log line there drops the client's
        // connection. The spec names stderr as the logging channel.
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .try_init()
    {
        // With `tracing-subscriber`'s `tracing-log` feature on, `try_init`
        // installs the subscriber and then bridges the `log` crate, which
        // fails if the application set up a `log` logger first. Ours is
        // installed by then, so only the bridge is missing: carry on.
        let ours_installed = !had_subscriber && tracing::dispatcher::has_been_set();
        if !ours_installed {
            // Shut down the background exporter tasks cleanly and avoid
            // clobbering already-installed global providers.
            guard.shutdown();
            return Err(TelemetryError::Subscriber(e.to_string()));
        }
        tracing::debug!(error = %e, "OTLP subscriber installed without the `log` bridge");
    }

    global::set_meter_provider(guard.meter_provider.clone());
    global::set_tracer_provider(guard.provider.clone());
    install_propagator_if_unset();

    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both protocols assemble their exporters without a live collector
    /// (each connects lazily), and an explicit protocol wins.
    #[tokio::test]
    async fn both_protocols_build() {
        for (protocol, endpoint) in [
            (OtlpProtocol::Grpc, "http://127.0.0.1:4317"),
            (OtlpProtocol::HttpProtobuf, "http://127.0.0.1:4318/"),
        ] {
            let config = OtlpConfig::new("svc")
                .with_protocol(protocol)
                .with_endpoint(endpoint);
            assert_eq!(config.resolved_protocol(), protocol);
            exporters(&config).expect("exporters build");
        }
    }

    /// A hosted collector is reached over TLS: an `https` endpoint builds a
    /// gRPC exporter (it failed to build with no TLS support compiled in).
    #[cfg(feature = "otlp-grpc")]
    #[tokio::test]
    async fn a_grpc_exporter_builds_for_an_https_collector() {
        let config = OtlpConfig::new("svc")
            .with_protocol(OtlpProtocol::Grpc)
            .with_endpoint("https://127.0.0.1:4317");
        exporters(&config).expect("an https gRPC exporter builds");
        assert!(grpc_tls(&config, "TURBOMCP_TEST_UNSET").is_some());
        let plain = OtlpConfig::new("svc").with_endpoint("http://127.0.0.1:4317");
        assert!(grpc_tls(&plain, "TURBOMCP_TEST_UNSET").is_none());
    }

    /// With both transports compiled in, the default is HTTP/protobuf, as
    /// the OTLP exporter specification says it SHOULD be.
    #[cfg(all(feature = "otlp-grpc", feature = "otlp-http"))]
    #[test]
    fn http_is_the_default_protocol() {
        if std::env::var_os("OTEL_EXPORTER_OTLP_PROTOCOL").is_some() {
            return;
        }
        assert_eq!(
            OtlpConfig::new("svc").resolved_protocol(),
            OtlpProtocol::HttpProtobuf
        );
    }
}
