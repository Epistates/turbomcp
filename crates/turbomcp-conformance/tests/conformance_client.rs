//! Scores the public client against the pinned official harness with reviewed
//! fixture corrections. No assertion is removed or weakened. Set
//! TURBOMCP_CONFORMANCE_UPSTREAM=1 to reproduce the unmodified upstream results.
//! See fixtures/README.md for source hashes, corrections, and raw limitations.

use std::path::PathBuf;

use turbomcp_conformance::harness::{
    self, CONFORMANCE_PKG, CheckResult, assert_conformance, load_baseline,
};

/// The revisions the harness has client scenarios for. `2025-06-18` has a
/// handful, but no requirement set of its own, so its scenarios are covered
/// cumulatively by the `2025-11-25` run.
const SPEC_VERSIONS: &[&str] = &["2025-11-25", "2026-07-28"];

/// A secondary floor; the exact inventory is the primary coverage gate.
const MIN_PASSING_PER_VERSION: usize = 200;

/// The client binary the harness spawns. Cargo builds it for us and hands over
/// its path, so the suite can never score a stale binary — the failure mode of
/// building and locating it by hand.
const CLIENT_BIN: &str = env!("CARGO_BIN_EXE_conformance-client");

/// The extension suite label used for inventory and baseline keys.
const EXTENSIONS_VERSION: &str = "extensions";

/// Minimum passing checks for `--suite extensions` (client credentials basic +
/// jwt, enterprise-managed-authorization, wif-jwt-bearer, dpop, and dpop-nonce).
const MIN_PASSING_EXTENSIONS: usize = 48;

fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("conformance-baseline-client.json")
}

fn extensions_baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("conformance-baseline-client-extensions.json")
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run the client suite at one spec version and return every check.
async fn run_harness(spec_version: &str) -> Vec<CheckResult> {
    let out_dir = TempDirGuard(harness::tempdir("client"));
    let mut command = tokio::process::Command::new("bunx");
    command.kill_on_drop(true).args(harness::BUNX_FLAGS);
    if harness::raw_upstream() {
        command.arg(CONFORMANCE_PKG);
    } else {
        // `--package` puts the pinned package's `.bin` first on PATH and runs
        // the system Node, which is how the fixture finds the bundle it patches.
        command
            .arg("--package")
            .arg(CONFORMANCE_PKG)
            .arg("node")
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/corrected-client.mjs"));
    }
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        command
            .arg("client")
            .arg("--command")
            .arg(CLIENT_BIN)
            .arg("--suite")
            .arg("all")
            .arg("--spec-version")
            .arg(spec_version)
            .arg("--output-dir")
            .arg(&out_dir.0)
            .output(),
    )
    .await
    .expect("conformance client harness timed out")
    .expect("spawn bunx conformance client");

    let checks = harness::parse_checks_from_dir(&out_dir.0, spec_version);
    assert!(
        !checks.is_empty(),
        "conformance client harness produced no check results for {spec_version}.\n\
         --- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("=== SUITE SUMMARY ===")
            && stdout.lines().any(|line| line.starts_with("Total:")),
        "harness did not complete: {stdout}"
    );
    assert!(
        output.status.success(),
        "harness exited {}: {stdout}",
        output.status
    );
    checks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_client_suite() {
    if !harness::toolchain_ready("conformance_client_suite") {
        return;
    }

    let mut checks = Vec::new();
    for spec_version in SPEC_VERSIONS {
        checks.extend(run_harness(spec_version).await);
    }

    if !harness::raw_upstream() {
        // Method-specific coverage must not collapse behind the shared check id.
        let labels: std::collections::BTreeSet<_> = checks
            .iter()
            .filter(|c| {
                c.spec_version == "2026-07-28"
                    && c.scenario == "http-standard-headers"
                    && c.is_pass()
            })
            .filter_map(|c| c.label.as_deref())
            .collect();
        for method in [
            "server_discover",
            "tools_list",
            "tools_call",
            "resources_list",
            "resources_read",
            "prompts_list",
            "prompts_get",
        ] {
            assert!(
                labels.contains(format!("ClientMcpMethodHeader_{method}").as_str()),
                "unexercised Mcp-Method for {method}"
            );
        }
        for method in ["tools_call", "resources_read", "prompts_get"] {
            assert!(
                labels.contains(format!("ClientMcpNameHeader_{method}").as_str()),
                "unexercised Mcp-Name for {method}"
            );
        }
        eprintln!(
            "Client fixture corrections v2 active; unmodified upstream mode: TURBOMCP_CONFORMANCE_UPSTREAM=1"
        );
    }
    // Score failures before inventory/bless so `TURBOMCP_CONFORMANCE_BLESS=1`
    // can never bless a failing run.
    assert_conformance(
        "conformance (client)",
        SPEC_VERSIONS,
        &checks,
        &load_baseline(&baseline_path()),
        MIN_PASSING_PER_VERSION,
    );
    for version in SPEC_VERSIONS {
        harness::assert_inventory("client", version, &checks);
    }
}

/// Run the client `--suite extensions` suite directly against the pinned
/// upstream package and return every check.
async fn run_extensions_harness() -> Vec<CheckResult> {
    let out_dir = TempDirGuard(harness::tempdir("client-extensions"));
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        tokio::process::Command::new("bunx")
            .kill_on_drop(true)
            .args(harness::BUNX_FLAGS)
            .arg(CONFORMANCE_PKG)
            .arg("client")
            .arg("--command")
            .arg(CLIENT_BIN)
            .arg("--suite")
            .arg("extensions")
            .arg("--output-dir")
            .arg(&out_dir.0)
            .output(),
    )
    .await
    .expect("conformance client extensions harness timed out")
    .expect("spawn bunx conformance client extensions");

    let checks = harness::parse_checks_from_dir(&out_dir.0, EXTENSIONS_VERSION);
    assert!(
        !checks.is_empty(),
        "conformance client extensions harness produced no check results.\n\
         --- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("=== SUITE SUMMARY ===")
            && stdout.lines().any(|line| line.starts_with("Total:")),
        "extensions harness did not complete: {stdout}"
    );
    checks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_client_extensions_suite() {
    if !harness::toolchain_ready("conformance_client_extensions_suite") {
        return;
    }

    let checks = run_extensions_harness().await;
    assert_conformance(
        "conformance (client extensions)",
        &[EXTENSIONS_VERSION],
        &checks,
        &load_baseline(&extensions_baseline_path()),
        MIN_PASSING_EXTENSIONS,
    );
    harness::assert_inventory("client-extensions", EXTENSIONS_VERSION, &checks);
}
