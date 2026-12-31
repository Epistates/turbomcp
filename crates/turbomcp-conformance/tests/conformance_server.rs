//! Drives the official MCP conformance suite
//! (`@modelcontextprotocol/conformance`, a Node CLI) against the in-process
//! [`everything::Everything`] TurboMCP server over Streamable HTTP.
//!
//! The harness connects as an MCP client to `--url <addr>/mcp`, runs each
//! *server* scenario, and reports per-check results. We stand the server up on
//! an ephemeral port, then shell out to `bunx
//! @modelcontextprotocol/conformance@<pin> server …`, parse its JSON, and assert
//! against an expected-failures baseline checked in beside this test
//! (`conformance-baseline-server.json`).
//!
//! The mirror image — the harness driving *our client* — is
//! `conformance_client.rs`. Everything they share is in
//! [`turbomcp_conformance::harness`].
//!
//! Requirements: `bunx` (bun) and Node on `PATH`. If `bunx` is absent the test
//! is skipped (logged), not failed — this crate is `exclude`d from the main gate
//! precisely so a missing Node toolchain never breaks `just test`. That graceful skip is
//! exactly how a gate comes to measure nothing, so it is opt-out: set
//! `TURBOMCP_CONFORMANCE_STRICT` and a missing toolchain is a failure instead.
//!
//! Run: `cd crates/turbomcp-conformance && cargo test -- --nocapture`

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use turbomcp::CancellationToken;
use turbomcp_conformance::everything;
use turbomcp_conformance::harness::{
    self, CONFORMANCE_PKG, CheckResult, assert_conformance, load_baseline,
};

/// Every protocol revision we advertise gets its own full harness run — a
/// server that answers three revisions has to be conformant on each of them,
/// and a regression on one is invisible from the others.
///
/// `2025-06-18` is absent because the harness has no requirement set for it;
/// it is covered by `turbomcp-protocol`'s step-down conversion tests instead.
const SPEC_VERSIONS: &[&str] = &["2025-11-25", "2026-07-28"];

/// Extension scenarios (`2026-07-28`): SEP-2663 Tasks (`tasks-*`) and SEP-2640
/// Skills (`sep-2640-skills-*`). The harness's versioned `--suite all` leaves
/// extensions out, so each runs on its own with `--force`.
///
/// `tasks-status-notifications` is included so its upstream skip is tracked in
/// the inventory — if a future harness release activates it, inventory drift
/// surfaces it immediately.
const EXTENSION_SCENARIOS: &[&str] = &[
    "tasks-capability-negotiation",
    "tasks-dispatch-and-envelope",
    "tasks-lifecycle",
    "tasks-mrtr-composition",
    "tasks-mrtr-input",
    "tasks-request-headers",
    "tasks-request-state-removal",
    "tasks-required-task-error",
    "tasks-status-notifications",
    "tasks-wire-fields",
    "sep-2640-skills-enumeration",
    "sep-2640-skills-manifest",
    "sep-2640-skills-directory",
];

/// Floor on passing checks per revision. Not a coverage target — a tripwire for
/// the suite silently degrading to nothing, which is how this gate ran green
/// against a harness that had no requirement set for the wire we serve as
/// `LATEST`. Today: 80 on `2025-11-25`, 147 on `2026-07-28`. This only fires if
/// a run collapses, and it is *not* to be lowered to make a red build green.
const MIN_PASSING_PER_VERSION: usize = 60;

fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("conformance-baseline-server.json")
}

/// Bind an ephemeral port, run the [`everything::Everything`] server on it,
/// and return its `/mcp` URL plus a shutdown handle.
async fn spawn_server() -> (String, CancellationToken, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind ephemeral port");
    let addr: SocketAddr = listener.local_addr().unwrap();

    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let handle = tokio::spawn(async move {
        everything::serve(listener, token)
            .await
            .expect("conformance server");
    });

    // Wait until the listener is actively accepting connections rather than
    // sleeping for a fixed duration.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "conformance server at {addr} did not become ready within 5s"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    (format!("http://{addr}/mcp"), shutdown, handle)
}

/// Guard that deletes a temporary conformance output directory on drop.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Which scenarios one harness run covers.
#[derive(Clone, Copy)]
enum Run<'a> {
    /// Every scenario the harness applies at the revision (`--suite all`).
    All,
    /// One scenario, run even when the harness wouldn't apply it on its own
    /// (an extension's: `--scenario <name> --force`).
    Forced(&'a str),
}

/// Run the harness against `url` at one spec version and return every check.
async fn run_harness(url: &str, spec_version: &str, run: Run<'_>) -> Vec<CheckResult> {
    let out_dir = TempDirGuard(harness::tempdir("server"));
    let output = tokio::time::timeout(
        Duration::from_secs(600),
        tokio::process::Command::new("bunx")
            .kill_on_drop(true)
            .args(harness::BUNX_FLAGS)
            .arg(CONFORMANCE_PKG)
            .arg("server")
            .arg("--url")
            .arg(url)
            .args(match run {
                Run::All => vec!["--suite", "all"],
                Run::Forced(scenario) => vec!["--scenario", scenario, "--force"],
            })
            .arg("--spec-version")
            .arg(spec_version)
            .arg("--verbose")
            .arg("--output-dir")
            .arg(&out_dir.0)
            .output(),
    )
    .await
    .expect("conformance server harness timed out")
    .expect("spawn bunx conformance");

    assert!(
        output.status.success(),
        "harness exited {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let checks = harness::parse_checks_from_dir(&out_dir.0, spec_version);
    assert!(
        !checks.is_empty(),
        "conformance harness produced no check results for {spec_version}.\n\
         --- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    checks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_server_suite() {
    if !harness::toolchain_ready("conformance_server_suite") {
        return;
    }

    // One server, every revision: the same dispatcher answers all of them, and
    // running each suite against the same process is what proves that.
    let (url, shutdown, handle) = spawn_server().await;
    let mut checks = Vec::new();
    for spec_version in SPEC_VERSIONS {
        checks.extend(run_harness(&url, spec_version, Run::All).await);
    }
    for scenario in EXTENSION_SCENARIOS {
        checks.extend(run_harness(&url, "2026-07-28", Run::Forced(scenario)).await);
    }
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

    // Score failures before inventory/bless so `TURBOMCP_CONFORMANCE_BLESS=1`
    // can never bless a failing run.
    assert_conformance(
        "conformance (server)",
        SPEC_VERSIONS,
        &checks,
        &load_baseline(&baseline_path()),
        MIN_PASSING_PER_VERSION,
    );
    for spec_version in SPEC_VERSIONS {
        harness::assert_inventory("server", spec_version, &checks);
    }
}
