//! Throughput and tail latency under concurrency, turbomcp and rmcp side by
//! side: each SDK's own client and server, the same one-tool server, over an
//! in-process pipe and over Streamable HTTP on loopback, on both revisions.
//!
//! Run explicitly:
//!
//! ```sh
//! cd crates/turbomcp-interop
//! cargo test --release --test load -- --ignored --nocapture
//! ```
//!
//! For each cell, `C` tasks share one client and call `add` in a loop for
//! `TURBOMCP_LOAD_SECS` (default 10) after a one-second warm-up. The table
//! reports calls per second and the p50 and p99 latency of a call. The
//! concurrency levels are `TURBOMCP_LOAD_CONCURRENCY` (default `1,16,64`);
//! `TURBOMCP_LOAD_SDKS` and `TURBOMCP_LOAD_TRANSPORTS` narrow the run
//! (defaults `turbomcp,rmcp` and `pipe,http`).
//! Set `TURBOMCP_LOAD_ROUNDS=4` to alternate SDK order across four trials.
//! The CSV appends a round number when more than one trial is requested.
//! Rows also go to `TURBOMCP_LOAD_OUT` (default `target/load/<unix time>.csv`).
//!
//! rmcp is left out over HTTP unless `TURBOMCP_LOAD_RMCP_HTTP` is set: its
//! Streamable HTTP client (3.13) opens a TCP connection for every call, and a
//! tight loop runs macOS out of local ports in under three seconds (16k
//! sockets in `TIME_WAIT`), which ends the run.
//!
//! Both SDKs run in this one process, one cell at a time, so memory isn't
//! reported: it would mix the two.

#[path = "../fixtures/adders.rs"]
mod adders;

use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adders::Era;

/// One client of either SDK, shared by every task in a cell.
enum Sdk {
    Turbo(Arc<turbomcp::client::Client>),
    Rmcp(Arc<rmcp::service::RunningService<rmcp::service::RoleClient, ()>>),
}

impl Sdk {
    async fn call(&self) {
        match self {
            Self::Turbo(client) => adders::turbomcp_call(client).await,
            Self::Rmcp(client) => adders::rmcp_call(client).await,
        }
    }
}

fn list(var: &str, default: &str) -> Vec<String> {
    std::env::var(var)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

/// Run `concurrency` tasks against `sdk` for `secs`; calls per second, p50
/// and p99 in microseconds.
async fn cell(sdk: Arc<Sdk>, concurrency: usize, secs: u64) -> (f64, u32, u32) {
    let warm = Instant::now() + Duration::from_secs(1);
    while Instant::now() < warm {
        sdk.call().await;
    }
    let begin = Instant::now();
    let deadline = begin + Duration::from_secs(secs);
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let sdk = sdk.clone();
        tasks.push(tokio::spawn(async move {
            let mut latencies = Vec::new();
            while Instant::now() < deadline {
                let start = Instant::now();
                sdk.call().await;
                latencies.push(u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX));
            }
            latencies
        }));
    }
    let mut all = Vec::new();
    for task in tasks {
        let samples = task.await.expect("load task");
        assert!(!samples.is_empty(), "load worker never completed a call");
        all.extend(samples);
    }
    let rate = all.len() as f64 / begin.elapsed().as_secs_f64();
    all.sort_unstable();
    (rate, percentile(&all, 0.50), percentile(&all, 0.99))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "explicit release load comparison"]
async fn load() {
    let secs = std::env::var("TURBOMCP_LOAD_SECS")
        .unwrap_or_else(|_| "10".into())
        .parse::<u64>()
        .expect("invalid TURBOMCP_LOAD_SECS");
    assert!(secs >= 1, "TURBOMCP_LOAD_SECS must be >= 1");
    let levels = concurrency_levels(
        &std::env::var("TURBOMCP_LOAD_CONCURRENCY").unwrap_or_else(|_| "1,16,64".into()),
    )
    .expect("expected positive concurrency levels");
    let rounds = std::env::var("TURBOMCP_LOAD_ROUNDS")
        .unwrap_or_else(|_| "1".into())
        .parse::<std::num::NonZeroUsize>()
        .expect("expected positive load rounds")
        .get();
    let mut measured = 0;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let out_path = std::env::var("TURBOMCP_LOAD_OUT").unwrap_or_else(|_| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/load/{started}.csv"))
            .to_string_lossy()
            .into_owned()
    });
    if let Some(dir) = std::path::Path::new(&out_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(dir).expect("output directory");
    }
    let mut out = std::fs::File::create(&out_path).expect("output file");
    writeln!(
        out,
        "transport,revision,sdk,concurrency,calls_per_sec,p50_us,p99_us{}",
        if rounds > 1 { ",round" } else { "" }
    )
    .expect("write");

    println!("| transport | revision | SDK | concurrency | calls/s | p50 µs | p99 µs |");
    println!("|---|---|---|---:|---:|---:|---:|");
    let sdks = list("TURBOMCP_LOAD_SDKS", "turbomcp,rmcp");
    for transport in list("TURBOMCP_LOAD_TRANSPORTS", "pipe,http") {
        let transport = transport.as_str();
        for (era, revision) in [(Era::Legacy, "2025-11-25"), (Era::Modern, "2026-07-28")] {
            let mut clients = Vec::new();
            for name in &sdks {
                if name == "rmcp"
                    && transport == "http"
                    && std::env::var_os("TURBOMCP_LOAD_RMCP_HTTP").is_none()
                {
                    continue;
                }
                let sdk = match (name.as_str(), transport) {
                    ("turbomcp", "pipe") => Sdk::Turbo(Arc::new(adders::turbomcp(era).await)),
                    ("turbomcp", "http") => Sdk::Turbo(Arc::new(adders::turbomcp_http(era).await)),
                    ("rmcp", "pipe") => Sdk::Rmcp(Arc::new(adders::rmcp(era).await)),
                    ("rmcp", "http") => Sdk::Rmcp(Arc::new(adders::rmcp_http(era).await)),
                    (other_sdk, other_transport) => {
                        panic!("unknown SDK/transport pair: ({other_sdk}, {other_transport})");
                    }
                };
                clients.push((name.clone(), Arc::new(sdk)));
            }
            for round in 1..=rounds {
                let suffix = if rounds > 1 {
                    format!(",{round}")
                } else {
                    String::new()
                };
                for &concurrency in &levels {
                    for (name, sdk) in &clients {
                        let (rate, p50, p99) = cell(sdk.clone(), concurrency, secs).await;
                        measured += 1;
                        println!(
                            "| {transport} | {revision} | {name} | {concurrency} | {rate:.0} | {p50} | {p99} |"
                        );
                        writeln!(
                        out,
                        "{transport},{revision},{name},{concurrency},{rate:.0},{p50},{p99}{suffix}"
                    )
                    .expect("write");
                    }
                }
                clients.reverse();
            }
        }
    }
    assert!(
        measured > 0,
        "load selection exercised no SDK/transport pair"
    );
    eprintln!("load: rows in {out_path}");
}

fn concurrency_levels(raw: &str) -> Option<Vec<usize>> {
    raw.split(',')
        .map(|s| s.trim().parse().ok().filter(|n| *n > 0))
        .collect()
}

#[test]
fn malformed_load_levels_do_not_silently_reduce_coverage() {
    for invalid in ["", "0", "1,,16", "16,wrong", "2,-1"] {
        assert!(concurrency_levels(invalid).is_none(), "{invalid}");
    }
    assert_eq!(concurrency_levels("1, 16"), Some(vec![1, 16]));
}
