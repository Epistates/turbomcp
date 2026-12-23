//! Opt-in diagnostics, separate from throughput measurements. Time admission
//! plus outbound queueing, sample the cost of encoding the same request, and
//! count TCP accepts after warming the pool at the measured concurrency.
#[path = "../fixtures/adders.rs"]
mod adders;

use axum::serve::ListenerExt;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use turbomcp::client::{
    ClientBuilder, ClientError, ConnectMode, HttpClientError, HttpClientTransport, OutboundRequest,
    RequestObserver, RequestScope,
};
use turbomcp::http::{HttpConfig, service};
use turbomcp::{Transport, TransportCapabilities};
use turbomcp_core::{Extensions, InvalidFrame, JsonRpcMessage, RequestId};

#[derive(Default)]
struct Stats {
    pending: Mutex<HashMap<RequestId, Instant>>,
    samples: Mutex<Vec<(Duration, Duration)>>,
    accepts: AtomicUsize,
}

struct Scope;

impl RequestScope for Scope {
    fn finish(self: Box<Self>, result: Result<&serde_json::Value, &ClientError>) {
        result.unwrap();
    }
}

impl RequestObserver for Stats {
    fn start(&self, req: &OutboundRequest<'_>) -> Box<dyn RequestScope> {
        if req.method == "tools/call"
            && let Some(id) = req.id
        {
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), Instant::now());
        }
        Box::new(Scope)
    }
}

struct Probe {
    http: HttpClientTransport,
    stats: Arc<Stats>,
    calls: usize,
}

impl Transport for Probe {
    type Error = HttpClientError;
    fn capabilities(&self) -> TransportCapabilities {
        self.http.capabilities()
    }
    fn invalid_frame(error: Self::Error) -> Result<InvalidFrame, Self::Error> {
        HttpClientTransport::invalid_frame(error)
    }
    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        self.send_with(msg, Extensions::new()).await
    }
    async fn send_with(
        &mut self,
        msg: JsonRpcMessage,
        facts: Extensions,
    ) -> Result<(), Self::Error> {
        if let JsonRpcMessage::Request(req) = &msg
            && req.method == "tools/call"
        {
            let now = Instant::now();
            let start = self.stats.pending.lock().unwrap().remove(&req.id).unwrap();
            self.calls += 1;
            // A prime interval avoids locking onto one worker at 16 or 64 callers.
            if self.calls.is_multiple_of(97) {
                let encode = Instant::now();
                std::hint::black_box(serde_json::to_string(&msg).unwrap());
                let elapsed = encode.elapsed();
                self.stats
                    .samples
                    .lock()
                    .unwrap()
                    .push((now - start, elapsed));
            }
        }
        self.http.send_with(msg, facts).await
    }
    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        self.http.recv().await
    }
    async fn recv_with(&mut self) -> Result<Option<(JsonRpcMessage, Extensions)>, Self::Error> {
        self.http.recv_with().await
    }
    async fn close(self) -> Result<(), Self::Error> {
        self.http.close().await
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "explicit release HTTP diagnostics"]
async fn profile() {
    println!(
        "revision,callers,calls,new_connections,samples,queue_p50_ns,queue_p99_ns,encode_p50_ns,encode_p99_ns"
    );
    for (revision, mode) in [
        ("2025-11-25", ConnectMode::Stateful),
        ("2026-07-28", ConnectMode::Stateless),
    ] {
        let stats = Arc::new(Stats::default());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let connections = Arc::clone(&stats);
        let listener = listener.tap_io(move |_| {
            connections.accepts.fetch_add(1, Ordering::Relaxed);
        });
        let app = axum::Router::new().fallback_service(service(
            adders::TurboAdder.into_server().build(),
            HttpConfig::new(),
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(
            ClientBuilder::new("profile", "1")
                .with_connect_mode(mode)
                .with_observer(stats.clone())
                .connect(Probe {
                    http: HttpClientTransport::new(url).unwrap(),
                    stats: stats.clone(),
                    calls: 0,
                })
                .await
                .unwrap(),
        );
        for n in [16, 64] {
            for seconds in [1, 5] {
                stats.samples.lock().unwrap().clear();
                stats.accepts.store(0, Ordering::Relaxed);
                let end = Instant::now() + Duration::from_secs(seconds);
                let mut workers = tokio::task::JoinSet::new();
                for _ in 0..n {
                    let client = Arc::clone(&client);
                    workers.spawn(async move {
                        let mut completed = 0usize;
                        while Instant::now() < end {
                            adders::turbomcp_call(&client).await;
                            completed += 1;
                        }
                        completed
                    });
                }
                let mut calls = 0;
                while let Some(result) = workers.join_next().await {
                    calls += result.unwrap();
                }
                if seconds == 1 {
                    continue;
                }
                let accepts = stats.accepts.load(Ordering::Relaxed);
                assert!(stats.pending.lock().unwrap().is_empty());
                let samples = stats.samples.lock().unwrap();
                let len = samples.len();
                assert!(len > 0);
                let (mut q, mut e): (Vec<_>, Vec<_>) = samples
                    .iter()
                    .map(|(q, e)| (q.as_nanos(), e.as_nanos()))
                    .unzip();
                q.sort_unstable();
                e.sort_unstable();
                let p99 = len * 99 / 100;
                println!(
                    "{revision},{n},{calls},{accepts},{len},{},{},{},{}",
                    q[len / 2],
                    q[p99],
                    e[len / 2],
                    e[p99]
                );
            }
        }
        drop(client);
        server.abort();
    }
}
