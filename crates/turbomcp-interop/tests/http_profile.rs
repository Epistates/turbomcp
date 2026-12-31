//! Opt-in diagnostics, separate from throughput measurements. Time admission
//! plus outbound queueing, sample the cost of encoding the same request, and
//! count TCP accepts after warming the pool at the measured concurrency.
#[path = "../fixtures/adders.rs"]
mod adders;

use axum::serve::ListenerExt;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use turbomcp::client::{
    ClientBuilder, ClientError, ConnectMode, DirectRequest, DirectRequestFuture, HttpClientError,
    HttpClientTransport, HttpDirectRequester, OutboundRequest, RequestObserver, RequestScope,
};
use turbomcp::http::{HttpConfig, service};
use turbomcp::{Transport, TransportCapabilities};
use turbomcp_core::{Extensions, InvalidFrame, JsonRpcMessage, JsonRpcRequest, RequestId};

/// Power-of-two shard count for in-flight request start timestamps, eliminating
/// single-mutex contention between concurrent callers and the transport actor.
const PENDING_SHARDS: usize = 64;

struct ShardedPending {
    shards: [Mutex<HashMap<RequestId, Instant>>; PENDING_SHARDS],
}

impl Default for ShardedPending {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
        }
    }
}

impl ShardedPending {
    fn shard_index(id: &RequestId) -> usize {
        match id {
            RequestId::Number(n) => (n.unsigned_abs() as usize) & (PENDING_SHARDS - 1),
            RequestId::String(s) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                s.hash(&mut hasher);
                (hasher.finish() as usize) & (PENDING_SHARDS - 1)
            }
        }
    }

    fn insert(&self, id: RequestId, started: Instant) {
        let shard = Self::shard_index(&id);
        self.shards[shard].lock().unwrap().insert(id, started);
    }

    fn remove(&self, id: &RequestId) -> Option<Instant> {
        let shard = Self::shard_index(id);
        self.shards[shard].lock().unwrap().remove(id)
    }

    fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.lock().unwrap().is_empty())
    }
}

#[derive(Default)]
struct Stats {
    pending: ShardedPending,
    /// `(queue_latency, sampled_message)` captured off the critical path:
    /// encoding is timed after the measurement burst rather than inline on the
    /// transport actor.
    samples: Mutex<Vec<(Duration, JsonRpcMessage)>>,
    accepts: AtomicUsize,
    direct_calls: AtomicUsize,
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
            self.pending.insert(id.clone(), Instant::now());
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
        let sampled = if let JsonRpcMessage::Request(req) = &msg
            && req.method == "tools/call"
        {
            let now = Instant::now();
            let start = self.stats.pending.remove(&req.id).unwrap();
            self.calls += 1;
            // A prime interval avoids locking onto one worker at 16 or 64 callers.
            self.calls
                .is_multiple_of(97)
                .then(|| (now - start, msg.clone()))
        } else {
            None
        };
        let result = self.http.send_with(msg, facts).await;
        // Record the sample after dispatching to `http.send_with`, and defer
        // JSON serialization timing until after the burst so the probe never
        // stalls the actor mid-window.
        if let Some(sample) = sampled {
            self.stats.samples.lock().unwrap().push(sample);
        }
        result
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

struct ProbeDirect {
    inner: HttpDirectRequester,
    stats: Arc<Stats>,
}

impl DirectRequest for ProbeDirect {
    fn supports_direct_requests(&self) -> bool {
        true
    }

    fn try_send_direct<'a>(
        &'a self,
        request: &'a JsonRpcRequest,
        facts: &'a Extensions,
    ) -> Option<DirectRequestFuture<'a>> {
        if !HttpDirectRequester::supports_request(request) {
            return None;
        }
        let sampled = if request.method == "tools/call" {
            let now = Instant::now();
            let start = self.stats.pending.remove(&request.id).unwrap();
            let call_num = self.stats.direct_calls.fetch_add(1, Ordering::Relaxed) + 1;
            // A prime interval avoids locking onto one worker at 16 or 64 callers.
            call_num
                .is_multiple_of(97)
                .then(|| (now - start, JsonRpcMessage::Request(request.clone())))
        } else {
            None
        };
        Some(Box::pin(async move {
            let result = self
                .inner
                .send_request(request, facts)
                .await
                .map_err(|err| match err {
                    HttpClientError::Closed => ClientError::Closed,
                    HttpClientError::InvalidFrame(frame) => ClientError::Decode(frame.to_string()),
                    other => ClientError::Transport(other.to_string()),
                });
            // Record the sample after dispatching to `inner.send_request`, and defer
            // JSON serialization timing until after the burst so the probe never
            // stalls the hot path mid-window.
            if let Some(sample) = sampled {
                self.stats.samples.lock().unwrap().push(sample);
            }
            result
        }))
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
        let http = HttpClientTransport::new(url).unwrap();
        let direct = Arc::new(ProbeDirect {
            inner: http.direct_requester(),
            stats: stats.clone(),
        });
        let client = Arc::new(
            ClientBuilder::new("profile", "1")
                .with_connect_mode(mode)
                .with_observer(stats.clone())
                .connect_with_direct(
                    Probe {
                        http,
                        stats: stats.clone(),
                        calls: 0,
                    },
                    direct,
                )
                .await
                .unwrap(),
        );
        for n in [16, 64] {
            for seconds in [1, 5] {
                stats.samples.lock().unwrap().clear();
                stats.accepts.store(0, Ordering::Relaxed);
                stats.direct_calls.store(0, Ordering::Relaxed);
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
                assert_eq!(stats.direct_calls.load(Ordering::Relaxed), calls);
                assert!(stats.pending.is_empty());
                let captured = std::mem::take(&mut *stats.samples.lock().unwrap());
                let len = captured.len();
                assert!(len > 0);
                // Time encoding off the critical path after the measured burst finishes.
                let (mut q, mut e): (Vec<_>, Vec<_>) = captured
                    .iter()
                    .map(|(queue_dur, msg)| {
                        let encode = Instant::now();
                        std::hint::black_box(serde_json::to_string(msg).unwrap());
                        (queue_dur.as_nanos(), encode.elapsed().as_nanos())
                    })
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

#[test]
fn sharded_pending_tracks_numeric_and_string_ids() {
    let pending = ShardedPending::default();
    assert!(pending.is_empty());
    let now = Instant::now();
    for i in 0..128_i64 {
        pending.insert(RequestId::Number(i), now);
        pending.insert(RequestId::String(format!("req-{i}")), now);
    }
    assert!(!pending.is_empty());
    for i in 0..128_i64 {
        assert!(pending.remove(&RequestId::Number(i)).is_some());
        assert!(
            pending
                .remove(&RequestId::String(format!("req-{i}")))
                .is_some()
        );
    }
    assert!(pending.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_direct_forwards_and_records_samples() {
    for mode in [ConnectMode::Stateful, ConnectMode::Stateless] {
        let stats = Arc::new(Stats::default());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback_service(service(
            adders::TurboAdder.into_server().build(),
            HttpConfig::new(),
        ));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = HttpClientTransport::new(url).unwrap();
        let direct = Arc::new(ProbeDirect {
            inner: http.direct_requester(),
            stats: stats.clone(),
        });
        assert!(direct.supports_direct_requests());
        let sub_req = JsonRpcRequest::new(1_i64, "subscriptions/listen", None);
        assert!(
            direct
                .try_send_direct(&sub_req, &Extensions::new())
                .is_none()
        );
        let client = ClientBuilder::new("probe-test", "1")
            .with_connect_mode(mode)
            .with_observer(stats.clone())
            .connect_with_direct(
                Probe {
                    http,
                    stats: stats.clone(),
                    calls: 0,
                },
                direct,
            )
            .await
            .unwrap();
        for _ in 0..100 {
            adders::turbomcp_call(&client).await;
        }
        assert_eq!(stats.direct_calls.load(Ordering::Relaxed), 100);
        assert!(stats.pending.is_empty());
        assert_eq!(stats.samples.lock().unwrap().len(), 1);
        drop(client);
        server.abort();
    }
}
