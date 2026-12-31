//! Shared plumbing for driving the official `@modelcontextprotocol/conformance`
//! CLI and scoring what it wrote.
//!
//! Both suites — the server one, where the harness connects to us, and the
//! client one, where it spawns us against its own mock servers — run the same
//! Node CLI, get the same `checks.json` shape back, and score it the same way
//! against a checked-in expected-failures baseline. Only the invocation
//! differs, so everything except the invocation lives here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The conformance package + version both suites are pinned to. `bunx`
/// resolves it into bun's global cache, never into this crate; pinning keeps
/// runs reproducible.
///
/// Fixture corrections are hash-pinned in fixtures/corrected-client.mjs.
/// Review them and both inventories whenever this package pin changes.
pub const CONFORMANCE_PKG: &str = "@modelcontextprotocol/conformance@0.2.0";

/// Flags every `bunx` run of [`CONFORMANCE_PKG`] starts with.
///
/// The package pin is exact, but its dependency tree resolves fresh from the
/// registry on a cold cache, with no lockfile. So:
///
/// - `--minimum-release-age 259200` skips any version younger than 3 days, so a
///   worm-published release in that tree is not run on its first days. A
///   developer machine already gets 3 days from a user-wide `~/.bunfig.toml`;
///   a CI runner has none, so it is passed here and both run under one rule.
///   (pnpm, which this replaced, held releases back one day by default.)
/// - `--ignore-scripts` runs no install script from that tree. The harness
///   needs none, and pnpm ran none by default either.
pub const BUNX_FLAGS: [&str; 3] = ["--minimum-release-age", "259200", "--ignore-scripts"];

/// Run the unmodified upstream client fixtures for comparison.
#[must_use]
pub fn raw_upstream() -> bool {
    std::env::var("TURBOMCP_CONFORMANCE_UPSTREAM").as_deref() == Ok("1")
}

/// Set this to turn the "no bun/Node toolchain" skip into a failure.
///
/// The skip exists for a developer who ran the whole crate incidentally, not
/// for a run that asked for conformance. CI and `just conformance` both set
/// this, because **a skip in CI is indistinguishable from a pass**.
pub const STRICT_ENV: &str = "TURBOMCP_CONFORMANCE_STRICT";

/// Is `bunx` runnable? (Skip the suite gracefully if not.)
#[must_use]
pub fn bunx_available() -> bool {
    std::process::Command::new("bunx")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Enforce [`STRICT_ENV`] against a missing toolchain. Returns `false` when the
/// caller should skip.
///
/// # Panics
/// When `bunx` is absent but [`STRICT_ENV`] is set — this run asked for
/// conformance and cannot deliver it.
#[must_use]
pub fn toolchain_ready(suite: &str) -> bool {
    if bunx_available() {
        return true;
    }
    assert!(
        std::env::var_os(STRICT_ENV).is_none(),
        "{STRICT_ENV} is set but `bunx` is not on PATH — this run asked for conformance \
         and cannot deliver it. Install bun, or unset {STRICT_ENV} to allow the skip.",
    );
    eprintln!("SKIP {suite}: `bunx` not found on PATH (bun and Node required).");
    false
}

/// The disposition of a single conformance check, from its `status` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// `SUCCESS` — a passing assertion.
    Pass,
    /// `FAILURE` — a failing assertion (counts against us unless baselined).
    Fail,
    /// `SKIPPED` — the harness had nothing to assert against, almost always
    /// because our runner never exercised the path the check watches.
    ///
    /// Kept apart from [`Info`](Disposition::Info) deliberately. A skip is not a
    /// pass, and folding the two hid eleven unscored checks behind a summary
    /// that read "0 failed": the SEP-2243 header mirror was only ever measured
    /// on tools methods, and three SEP-2575 capability checks never ran at all.
    Skip,
    /// `WARNING` — a separately tracked conformance shortfall.
    Warning,
    /// `INFO` — informational wire tracing. Mostly the
    /// harness's own wire trace (`incoming-request` / `outgoing-response`).
    Info,
}

/// One conformance check outcome, projected from the harness's JSON output.
#[derive(Debug, Clone)]
pub struct CheckResult {
    /// The spec revision the harness was run against.
    pub spec_version: String,
    /// The scenario that produced this check.
    pub scenario: String,
    /// The check's own name/id.
    pub name: String,
    /// Human-readable subcheck name (several HTTP checks share one id).
    pub label: Option<String>,
    /// Pass, fail, or informational.
    pub disposition: Disposition,
    /// The harness's message, when it wrote one.
    pub message: Option<String>,
}

impl CheckResult {
    /// Baseline key. The spec version leads because the same check can be
    /// legitimately N/A on one revision and required on another.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}::{}::{}", self.spec_version, self.scenario, self.name)
    }

    /// Did this check fail?
    #[must_use]
    pub fn is_fail(&self) -> bool {
        self.disposition == Disposition::Fail
    }

    /// Did this check pass?
    #[must_use]
    pub fn is_pass(&self) -> bool {
        self.disposition == Disposition::Pass
    }

    /// Did the harness skip this check for want of anything to assert against?
    #[must_use]
    pub fn is_skip(&self) -> bool {
        self.disposition == Disposition::Skip
    }
}

/// A unique temp dir for one harness run's `results/`.
///
/// # Panics
/// If the directory cannot be created.
#[must_use]
pub fn tempdir(tag: &str) -> PathBuf {
    let unique = format!(
        "turbomcp-conformance-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).expect("create temp results dir");
    dir
}

/// Walk a harness `--output-dir`, reading every `checks.json` under it.
///
/// The two suites lay results out differently — the server one writes
/// `server-<scenario>-<timestamp>/`, the client one writes
/// `<scenario>-<timestamp>/` and nests namespaced scenarios a level deeper
/// (`auth/<scenario>-<timestamp>/`) — so this recurses and derives the scenario
/// from whichever directory actually held the file.
///
/// # Panics
/// If a results directory cannot be read or a check file is malformed.
#[must_use]
pub fn parse_checks_from_dir(dir: &Path, spec_version: &str) -> Vec<CheckResult> {
    let mut out = Vec::new();
    collect_dir(dir, spec_version, "", &mut out);
    out
}

fn collect_dir(dir: &Path, spec_version: &str, prefix: &str, out: &mut Vec<CheckResult>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot enumerate {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("cannot read conformance directory entry");
        let kind = entry
            .file_type()
            .expect("cannot inspect conformance directory entry");
        assert!(
            !kind.is_symlink(),
            "unexpected symlink in conformance results"
        );
        if !kind.is_dir() {
            continue;
        }
        let path = entry.path();
        let dir_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .expect("invalid scenario name");
        let checks_json = path.join("checks.json");
        if checks_json
            .try_exists()
            .expect("cannot inspect checks.json")
        {
            assert!(
                checks_json
                    .symlink_metadata()
                    .expect("missing checks.json")
                    .is_file(),
                "expected a regular checks.json file"
            );
            let scenario = format!("{prefix}{}", strip_run_suffix(dir_name));
            let text = std::fs::read_to_string(&checks_json)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", checks_json.display()));
            let value: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("corrupt JSON in {}: {e}", checks_json.display()));
            collect_checks(spec_version, &scenario, &value, out);
            continue;
        }

        // An intermediate namespace directory (`auth/`), not a run.
        let nested = format!("{prefix}{dir_name}/");
        collect_dir(&path, spec_version, &nested, out);
    }
}

/// Strip the harness's `server-` prefix and `-<timestamp>` suffix from a run
/// directory, leaving the scenario name. Timestamps are what make an id
/// unstable across runs, so a baseline entry has to be free of them.
fn strip_run_suffix(dir_name: &str) -> &str {
    let body = dir_name.strip_prefix("server-").unwrap_or(dir_name);
    // `<scenario>-<ISO timestamp>`; the timestamp's own dashes mean splitting
    // from the right on the first `-` that starts a 4-digit year.
    // `<scenario>-<YYYY-MM-DD>T<HH-MM-SS>-<mmm>Z`, anchored on the year.
    //
    // This used to split on the last literal `-20`, which the timestamp's own
    // later fields can also contain: a `-20x` millisecond, a 20th minute or a
    // 20th second. When that happened the split landed inside the timestamp and
    // the scenario kept most of it, so the check id changed shape from one run
    // to the next and no baseline entry could match it. A baselined expected
    // failure then reports as an unexpected one, which reads as a flaky suite
    // rather than as this.
    //
    // Scanning from the right matters: scenario names carry year-shaped runs of
    // their own (`json-schema-2020-12-preservation`, `sep-2243-...`), and only
    // the last one is the timestamp.
    body.char_indices()
        .rev()
        .find(|&(i, c)| c == '-' && starts_with_year(body, i + 1))
        .map_or(body, |(i, _)| &body[..i])
}

/// Does `s` read `YYYY-` at `start`? Four ASCII digits then a dash.
fn starts_with_year(s: &str, start: usize) -> bool {
    s.as_bytes()
        .get(start..start + 5)
        .is_some_and(|w| w[..4].iter().all(u8::is_ascii_digit) && w[4] == b'-')
}

/// Extract check objects from a `checks.json` payload. The harness writes a
/// top-level JSON array of check objects, each with an uppercase `status`
/// (`SUCCESS` / `FAILURE` / `INFO` / `WARNING`), an `id`/`name`, and an
/// optional `errorMessage`.
fn collect_checks(
    spec_version: &str,
    scenario: &str,
    value: &serde_json::Value,
    out: &mut Vec<CheckResult>,
) {
    let array = if let Some(arr) = value.as_array() {
        arr
    } else if let Some(arr) = value.get("checks").and_then(|c| c.as_array()) {
        arr
    } else {
        panic!("invalid checks.json structure for {spec_version} {scenario}");
    };

    for (i, check) in array.iter().enumerate() {
        let name = check
            .get("id")
            .or_else(|| check.get("name"))
            .or_else(|| check.get("description"))
            .and_then(|v| v.as_str())
            .map_or_else(|| format!("check-{i}"), std::string::ToString::to_string);

        let status = check
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let disposition = match status.as_str() {
            "SUCCESS" | "PASS" | "PASSED" | "OK" => Disposition::Pass,
            "FAILURE" | "FAIL" | "FAILED" | "ERROR" => Disposition::Fail,
            "SKIPPED" | "SKIP" => Disposition::Skip,
            "WARNING" => Disposition::Warning,
            "INFO" => Disposition::Info,
            _ => panic!("unknown harness check status: {status}"),
        };

        let message = check
            .get("errorMessage")
            .or_else(|| check.get("message"))
            .or_else(|| check.get("error"))
            .and_then(|v| v.as_str())
            .map(std::string::ToString::to_string);

        out.push(CheckResult {
            label: check
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            spec_version: spec_version.to_string(),
            scenario: scenario.to_string(),
            name,
            disposition,
            message,
        });
    }
}

/// Load an expected-failures baseline: a JSON array of
/// `"<spec>::<scenario>::<check>"` ids. A missing file is an empty baseline;
/// an unreadable or corrupt baseline file fails loudly.
///
/// # Panics
/// If the baseline file exists but cannot be read or parsed as a JSON array of strings.
#[must_use]
pub fn load_baseline(path: &Path) -> BTreeSet<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(e) => panic!("failed to read baseline {}: {e}", path.display()),
    };
    serde_json::from_str::<Vec<String>>(&text)
        .unwrap_or_else(|e| panic!("corrupt baseline JSON in {}: {e}", path.display()))
        .into_iter()
        .collect()
}

/// Score a run against a baseline and report it, panicking on any regression.
///
/// `floor` guards the shape of failure a baseline cannot catch: **"0 failures"
/// is also what a suite that ran nothing reports**, so each revision must show
/// evidence it was actually exercised.
///
/// # Panics
/// On an unexpected failure, a stale baseline entry, or a revision that
/// produced fewer than `floor` passing checks.
pub fn assert_conformance(
    suite: &str,
    spec_versions: &[&str],
    checks: &[CheckResult],
    baseline: &BTreeSet<String>,
    floor: usize,
) {
    let passed: Vec<&CheckResult> = checks.iter().filter(|c| c.is_pass()).collect();
    let failed: Vec<&CheckResult> = checks.iter().filter(|c| c.is_fail()).collect();
    let skipped: Vec<&CheckResult> = checks.iter().filter(|c| c.is_skip()).collect();
    let warnings = checks
        .iter()
        .filter(|c| c.disposition == Disposition::Warning)
        .count();
    let info = checks.len() - passed.len() - failed.len() - skipped.len() - warnings;

    let unexpected: Vec<&&CheckResult> = failed
        .iter()
        .filter(|c| !baseline.contains(&c.id()))
        .collect();

    // Stale baseline entries: listed as expected-failure but now passing.
    let failing_ids: BTreeSet<String> = failed.iter().map(|c| c.id()).collect();
    let stale: Vec<&String> = baseline
        .iter()
        .filter(|id| !failing_ids.contains(*id))
        .collect();

    eprintln!(
        "\n=== TurboMCP {suite} ({}) ===\n  checks: {} total, {} passed, {} failed ({} expected, {} unexpected), {} skipped, {warnings} warnings, {info} info\n  baseline entries: {} ({} stale)",
        spec_versions.join(" + "),
        checks.len(),
        passed.len(),
        failed.len(),
        failed.len() - unexpected.len(),
        unexpected.len(),
        skipped.len(),
        baseline.len(),
        stale.len(),
    );

    for warning in checks
        .iter()
        .filter(|c| c.disposition == Disposition::Warning)
    {
        eprintln!("  WARNING {}", warning.id());
    }

    // Per revision, because the totals hide a version that contributed nothing.
    let per_version: Vec<(&&str, usize)> = spec_versions
        .iter()
        .map(|v| (v, passed.iter().filter(|c| c.spec_version == **v).count()))
        .collect();
    for (spec_version, n) in &per_version {
        eprintln!("  {spec_version}: {n} passed (floor {floor})");
    }

    // Listed, not just counted. A skip means the runner never drove the path the
    // check watches, so the fix is on our side and invisible unless named.
    //
    // Keyed on the message too, not just the id: one check id skips once per
    // method it could not observe, and collapsing on the id alone would show one
    // of them and silently drop the rest.
    if !skipped.is_empty() {
        eprintln!("\n--- skipped checks (runner never exercised these) ---");
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for c in &skipped {
            let message = c.message.clone().unwrap_or_default();
            if seen.insert((c.id(), message.clone())) {
                eprintln!("  {}  {message}", c.id());
            }
        }
    }

    if !failed.is_empty() {
        eprintln!("\n--- failing checks ---");
        for c in &failed {
            let tag = if baseline.contains(&c.id()) {
                "expected"
            } else {
                "UNEXPECTED"
            };
            eprintln!(
                "  [{tag}] {}  {}",
                c.id(),
                c.message.as_deref().unwrap_or("")
            );
        }
    }

    assert!(
        unexpected.is_empty(),
        "{} unexpected conformance failure(s) in {suite} — see the list above. Add them to \
         the baseline only after confirming they are optional/unimplemented features, not \
         spec-compliance bugs.",
        unexpected.len(),
    );
    assert!(
        stale.is_empty(),
        "stale {suite} baseline entries (now passing — remove them): {stale:?}",
    );
    for (spec_version, n) in &per_version {
        assert!(
            *n >= floor,
            "only {n} passing {suite} checks for {spec_version} (floor {floor}) — \
             the harness ran but produced almost nothing, which is a broken run, not a pass",
        );
    }
}

/// Require the pinned suite's unique successful checks and explicit skips.
/// Repeated HTTP probes cannot inflate this inventory; missing or newly
/// unexercised checks fail even when the upstream harness reports no failures.
/// # Panics
/// Panics on inventory drift, which must be reviewed with a harness update.
pub fn assert_inventory(suite: &str, version: &str, checks: &[CheckResult]) {
    let raw = match suite {
        "client" if raw_upstream() => include_str!("../conformance-inventory-client-upstream.json"),
        "client" => include_str!("../conformance-inventory-client.json"),
        "client-extensions" => include_str!("../conformance-inventory-client-extensions.json"),
        "server" => include_str!("../conformance-inventory-server.json"),
        _ => panic!("unknown conformance suite"),
    };
    let inventory: serde_json::Value = serde_json::from_str(raw).expect("inventory JSON");
    if std::env::var("TURBOMCP_CONFORMANCE_BLESS").as_deref() == Ok("1") {
        bless_inventory(suite, version, checks);
        return;
    }
    assert_eq!(
        inventory["package"].as_str(),
        Some(CONFORMANCE_PKG),
        "inventory package pin"
    );
    for (key, disposition) in [
        ("passed", Disposition::Pass),
        ("skipped", Disposition::Skip),
        ("warnings", Disposition::Warning),
    ] {
        let prefix = format!("{version}::");
        let expected: BTreeSet<String> = inventory[key]
            .as_array()
            .expect("inventory array")
            .iter()
            .map(|v| v.as_str().expect("inventory key"))
            .filter(|v| v.starts_with(&prefix))
            .map(str::to_owned)
            .collect();
        let actual: BTreeSet<String> = checks
            .iter()
            .filter(|c| c.spec_version == version && c.disposition == disposition)
            .map(CheckResult::id)
            .collect();
        assert_eq!(actual, expected, "{suite} {version} {key} inventory drift");
    }
}

/// `TURBOMCP_CONFORMANCE_BLESS=1`: rewrite `version`'s entries in the suite's
/// inventory from what this run observed, under the current package pin, and
/// leave the other versions' entries alone. For a harness update only; the
/// diff is what gets reviewed.
fn bless_inventory(suite: &str, version: &str, checks: &[CheckResult]) {
    let baseline_file = match suite {
        "client-extensions" => "conformance-baseline-client-extensions.json",
        "client" => "conformance-baseline-client.json",
        _ => "conformance-baseline-server.json",
    };
    let baseline = load_baseline(&Path::new(env!("CARGO_MANIFEST_DIR")).join(baseline_file));
    assert!(
        !checks
            .iter()
            .any(|c| c.spec_version == version && c.is_fail() && !baseline.contains(&c.id())),
        "refusing to bless {suite} {version} inventory while unexpected checks are failing"
    );
    let file = match suite {
        "client" if raw_upstream() => "conformance-inventory-client-upstream.json",
        "client" => "conformance-inventory-client.json",
        "client-extensions" => "conformance-inventory-client-extensions.json",
        _ => "conformance-inventory-server.json",
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
    // From disk, not the inventory compiled into this test: an earlier
    // version blessed in the same run has already rewritten the file, and
    // starting from the compiled copy put that version's old entries back.
    let mut inventory: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read inventory"))
            .expect("inventory JSON");
    inventory["package"] = serde_json::Value::from(CONFORMANCE_PKG);
    let prefix = format!("{version}::");
    for (key, disposition) in [
        ("passed", Disposition::Pass),
        ("skipped", Disposition::Skip),
        ("warnings", Disposition::Warning),
    ] {
        let mut entries: BTreeSet<String> = inventory[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .filter(|v| !v.starts_with(&prefix))
            .map(str::to_owned)
            .collect();
        entries.extend(
            checks
                .iter()
                .filter(|c| c.spec_version == version && c.disposition == disposition)
                .map(CheckResult::id),
        );
        inventory[key] = entries.into_iter().collect();
    }
    let mut text = serde_json::to_string_pretty(&inventory).expect("inventory JSON");
    text.push('\n');
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, text).expect("write temp inventory");
    std::fs::rename(&tmp, &path).expect("rename temp inventory into place");
    eprintln!("blessed {suite} {version} into {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::{collect_checks, strip_run_suffix};

    #[test]
    #[should_panic(expected = "invalid checks.json structure")]
    fn invalid_report_is_not_an_empty_success() {
        collect_checks(
            "test",
            "scenario",
            &serde_json::json!({"checks": {}}),
            &mut Vec::new(),
        );
    }

    #[test]
    #[should_panic(expected = "unknown harness check status")]
    fn missing_status_is_not_a_success() {
        collect_checks(
            "test",
            "scenario",
            &serde_json::json!([{"id":"missing"}]),
            &mut Vec::new(),
        );
    }

    #[test]
    fn repeated_ids_preserve_failures() {
        let mut results = Vec::new();
        collect_checks(
            "test",
            "scenario",
            &serde_json::json!({"checks":[
                {"id":"same","status":"PASS"}, {"id":"same","status":"FAIL"}
            ]}),
            &mut results,
        );
        assert_eq!(results.len(), 2);
        assert!(results[0].is_pass() && results[1].is_fail());
    }

    #[test]
    fn strips_the_run_timestamp() {
        assert_eq!(
            strip_run_suffix("http-standard-headers-2026-09-07T19-24-24-390Z"),
            "http-standard-headers"
        );
        assert_eq!(
            strip_run_suffix("server-tools_call-2026-09-07T19-24-24-390Z"),
            "tools_call"
        );
    }

    #[test]
    fn strips_it_when_the_timestamp_also_contains_a_year_prefix() {
        // The cases the previous `rsplit_once("-20")` split in the wrong place,
        // leaving most of the timestamp attached and the baseline key unmatchable.
        for dir in [
            "http-standard-headers-2026-09-07T19-29-08-204Z", // `-20x` milliseconds
            "http-standard-headers-2026-09-07T19-20-08-390Z", // 20th minute
            "http-standard-headers-2026-09-07T19-29-20-390Z", // 20th second
        ] {
            assert_eq!(strip_run_suffix(dir), "http-standard-headers", "{dir}");
        }
    }

    #[test]
    fn keeps_year_shaped_runs_inside_the_scenario_name() {
        assert_eq!(
            strip_run_suffix("json-schema-2020-12-preservation-2026-09-07T19-24-24-390Z"),
            "json-schema-2020-12-preservation"
        );
    }

    #[test]
    fn leaves_a_name_without_a_timestamp_alone() {
        assert_eq!(strip_run_suffix("initialize"), "initialize");
    }
}
