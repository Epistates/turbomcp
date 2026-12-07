//! The OTLP pipeline delivers what it records to a collector, on each
//! protocol, as `init_otlp` is documented to be used: started inside a Tokio
//! runtime, flushed while it runs.
//!
//! A stand-in collector (axum, on its own runtime) counts the requests each
//! signal path receives; it answers `200` with an empty body, which is an
//! empty `Export*ServiceResponse`.
#![cfg(feature = "otlp-http")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use opentelemetry::trace::{Tracer as _, TracerProvider as _};
use turbomcp_telemetry::{OtlpConfig, OtlpProtocol, init_otlp_providers};

/// What a stand-in collector has received.
#[derive(Default)]
struct Received {
    traces: AtomicUsize,
    metrics: AtomicUsize,
}

/// A collector on a port of its own: its address, and what it received.
fn collector() -> (String, Arc<Received>) {
    let received = Arc::new(Received::default());
    let traces = Arc::clone(&received);
    let metrics = Arc::clone(&received);
    let (bound, address) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let app = axum::Router::new()
                .route(
                    "/v1/traces",
                    axum::routing::post(move || {
                        traces.traces.fetch_add(1, Ordering::SeqCst);
                        async { "" }
                    }),
                )
                .route(
                    "/v1/metrics",
                    axum::routing::post(move || {
                        metrics.metrics.fetch_add(1, Ordering::SeqCst);
                        async { "" }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            bound
                .send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    (address.recv().unwrap(), received)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spans_and_metrics_reach_the_collector_over_http() {
    let (endpoint, received) = collector();
    let guard = init_otlp_providers(
        OtlpConfig::new("svc")
            .with_protocol(OtlpProtocol::HttpProtobuf)
            .with_endpoint(endpoint),
    )
    .expect("the pipeline builds");
    guard
        .tracer_provider()
        .tracer("probe")
        .in_span("probe", |_| {});
    opentelemetry::metrics::MeterProvider::meter(guard.meter_provider(), "probe")
        .u64_counter("probe")
        .build()
        .add(1, &[]);
    // The SDK exports on its own threads; flushing waits for them.
    tokio::task::spawn_blocking(move || {
        guard.force_flush();
        guard.shutdown();
    })
    .await
    .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while received.traces.load(Ordering::SeqCst) == 0
        || received.metrics.load(Ordering::SeqCst) == 0
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the collector received {} trace and {} metric exports",
            received.traces.load(Ordering::SeqCst),
            received.metrics.load(Ordering::SeqCst),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// On a current-thread runtime, as stdio servers often use, dropping the
/// guard still flushes over HTTP: its exporters need no runtime to run on.
#[tokio::test]
async fn dropping_the_guard_flushes_over_http_on_a_current_thread_runtime() {
    let (endpoint, received) = collector();
    let guard = init_otlp_providers(
        OtlpConfig::new("svc")
            .with_protocol(OtlpProtocol::HttpProtobuf)
            .with_endpoint(endpoint),
    )
    .expect("the pipeline builds");
    guard
        .tracer_provider()
        .tracer("probe")
        .in_span("probe", |_| {});
    drop(guard);
    assert!(
        received.traces.load(Ordering::SeqCst) > 0,
        "the guard's drop exported nothing"
    );
}
