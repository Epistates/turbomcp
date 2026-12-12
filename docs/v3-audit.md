# TurboMCP 3.8.0-rc.1 release audit

Reviewed on 2026-12-11 against the Rust 1.95 minimum and [MCP 2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/schema). This review combines workspace checks with targeted source review. It does not certify every transport, extension, or production deployment.

## Release decisions

* **YubiHSM** now uses yubihsm2 0.45.3. The all-feature graph no longer contains crypto-bigint 0.5.5. The exception for RUSTSEC-2026-0387 was removed.
* **Time APIs** now use Jiff 1.1.1. The public Rust type changes require [downstream migration](../MIGRATION.md). OAuth2 and Worker still bring in Chrono transitively. RUSTSEC-2026-0543 is the remaining maintenance warning.
* **Compiler compatibility** now starts at Rust 1.95.0 across all 26 packages, including the demo. Worker 0.9.0, parking_lot 0.13.0 and scheduled-thread-pool 0.2.8 are in the lockfile. The workspace direct dependency scan reports no newer releases. Upstream requirements still constrain generic-array 0.14.7 and matchit 0.8.4.
* **Redis** now uses Fred 10.1.0. The all-feature license check passes without adding a BSL-1.0 exception. Both topologies need scripting support. Standalone keys are unchanged. Cluster mode needs a [drained cutover](../crates/turbomcp-dpop/README.md) because it uses a different replay namespace.
* **Container deployment** now packages the workspace's stdio demo. The previous image referenced a nonexistent binary. Use `docker compose run --rm -T server` with a stdio client. This demo has no HTTP listener or health endpoint. Verify the image on a Docker host before deployment.
* **Lint coverage** varies by package. Cargo reports missing workspace lint inheritance. Review the documentation lint backlog before enabling inheritance across every package.

## Protocol and performance

The shared router now requires a string protocolVersion and object capabilities during initialize, including when the caller supplies a negotiated version. Unknown string versions still negotiate a supported fallback. The router moves the request ID and initialization payload instead of cloning them.

A quick Criterion sample on Apple Silicon measured stdio parsing with `cargo bench --locked -p turbomcp-stdio --features internal-bench --bench line_parse -- --quick`.

| Message bytes | Point estimate |
| ---: | ---: |
| 128 | 1.002 µs |
| 1,024 | 1.703 µs |
| 8,192 | 1.332 µs |
| 65,536 | 6.291 µs |

The parser sample predates the final dependency refresh. Builds ran concurrently. Repeat on an idle deployment-class host before using these figures as thresholds.

Before the Jiff migration the native demo handled 2,293,744 validated add calls in 60 seconds with 16 requests per batch. The client measured 38,229 calls per second with p50 0.250 ms, p95 0.381 ms and p99 0.466 ms. After migration, the same harness measured 1,733,712 calls in 60 seconds, or 28,895 calls per second with p50 0.277 ms, p95 0.690 ms and p99 1.638 ms. The workspace tests ran concurrently. The add handler does not perform time conversions. A second 60-second run after the tests finished measured 26,968 calls per second and p99 2.157 ms. Alternating older and migrated binaries over four six-second runs yielded 38,120–38,707 and 37,681–37,857 calls per second respectively. The longer-run slowdown remains unexplained. These samples do not establish a performance improvement. This measures one local stdio process in the development profile. Network, multitenant and hardware-backed workloads require separate measurement.

Run the same exercise from the repository root.

```sh
cargo build --locked -p turbomcp-demo
python3 demo/check_stdio.py --seconds 60 -- target/debug/turbomcp-demo
```

The Python MCP SDK independently negotiated 2025-11-25, listed tools and confirmed that adding 40 and 2 returned 42. The CI smoke test exercises the container with the same stdio harness and checks error handling, overflow and shutdown.

## Verification record

The Rust 1.95 workspace check, browser WASM, WASI, demo build and Compose configuration validation passed. The local Docker daemon was unavailable and Colima could not start. The image and hardware-backed signing remain unverified.

Cargo deny passed with all features. Cargo audit reported only the Chrono maintenance warning. The fresh audit scanned 652 dependencies against 1,641 advisories.

The locked all-feature workspace run passed 2,792 tests with zero failures and 257 ignored. One of those ignored tests subsequently passed on standalone Redis and a three-primary Redis Cluster, each with plaintext and TLS connections. The fixture uses a temporary CA and checks duplicate claims, expiration, client isolation and usage counts. It does not simulate failover. The remaining 256 ignored tests were not exercised.

All 25 publishable crates packaged and built from their archives. After making three DPoP dependencies optional, the DPoP archive, individual feature checks, Redis integration suite and Clippy passed again. No artifacts were published. The public time type changes still need a compatibility decision before a stable release.

## CI review

* A single workspace test invocation replaces overlapping unit and integration selections. The local test recipe also avoids running Clippy a second time for examples.
* Compiler-aware dependency caching replaces the target cache that was cleared before the save step. Superseded PR runs are cancelled. Documentation-only changes skip Rust builds when the comparison base is available.
* All four fuzz targets share one job. The scheduled run saves one combined corpus. The separate fuzz lockfile was refreshed to replace yanked Serde releases, audited and checked on nightly.
* Tag and manual runs check version consistency and package the complete publishable workspace. The tag guard accepted the candidate version and rejected an older tag in local checks.
* Clippy, rustfmt, actionlint and ShellCheck passed. The GitHub-hosted workflows and timed fuzz campaigns have not run here. Compare hosted job durations and cache hits before quantifying compute savings.
