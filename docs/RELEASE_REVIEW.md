# TurboMCP 4.0.0-beta.4 release review

December 11, 2026 · Starting revision `41d52da3` · macOS arm64

## Decision

Keep the layered design and the beta label. A handler can serve three MCP
revisions through one neutral model. That is a useful compatibility boundary
to preserve. The strongest independent evidence covers two revisions. The
highest priority for stable is to close the remaining evidence gaps for the
APIs that will carry a compatibility promise.

This review combined dependency analysis, selected source inspection, builds,
regression tests and external protocol checks. It does not certify every line,
deployment, extension or dependency. The [test inventory](TESTING.md) maps
individual contracts to executable checks.

## What changed

| Finding | Change and regression evidence |
| --- | --- |
| Global budgets could exceed Tokio's capacity or the number of permits shutdown could acquire in one operation. | The service now caps both construction and draining consistently. `extreme_limits_preserve_zero_and_drain_every_permit` covers both endpoints. |
| The HTTP client could panic with a very large POST limit or report zero while allowing one request. | Store the effective capacity and use it in diagnostics. `post_limit_matches_the_effective_capacity` covers zero, ordinary and maximum inputs. |
| A push subscription could keep buffering indefinitely. A reader persisting the cursor could skip unread events on reconnect. | Buffer 128 items per subscription plus one terminal outcome. Advance the cursor on read. Test slow consumers, cursor clearing, cancellation and the race between a queued notification and a final response. |
| A stalled webhook could accumulate gap notices even after reaching its event limit. | Reserve event capacity atomically and coalesce queued gaps at the first missing position. A regression test queues 1,000 notices and expects one. |
| The audit recipe could return success after a failed or missing scanner. Dependency lookup failures could pass checks for absent dependencies. | Propagate Cargo failures, scan all six lockfiles, and resolve each graph before checking membership. Both recipes returned exit code 42 with a deliberately failing Cargo stub. |
| The main lockfile contained yanked Serde packages. The excluded interop graph selected the unmaintained chrono compatibility feature. | Upgrade Serde across all lockfiles and use rmcp 3.13 with explicit features. Reject future yanks in the main cargo-deny graph. |

The Events buffer is an item count. Memory still depends on payload size,
concurrent subscriptions and the consumer's processing speed. The cursor tracks
delivery to the caller. Applications should persist it only after successful
processing. Replay also depends on the source retaining the requested position.

## Verification

Workspace tests ran in an isolated build directory with test optimization
disabled. Feature enumeration used a separate source snapshot during the
review. The isolated consumers and final workspace tests used the working tree. The published
[MCP specification](https://modelcontextprotocol.io/specification/2026-07-28)
matches the newest revision in the repository.

| Check | Result |
| --- | --- |
| Locked workspace tests, all features | 1,787 passed including 43 documentation tests. Zero failures. Only the separately measured soak was ignored. |
| All targets and features with Clippy warnings denied | Passed |
| Individual crate builds with cargo-hack and dev dependencies removed | 107 configurations passed. This covers individual features, defaults, no defaults and all features where applicable. |
| Facade feature pairs | 348 configurations compiled with development dependencies removed. This covers pairs, not the full powerset. |
| Standalone consumers | 22 documented expressions, the minimal renamed server, CLI help and a negative macro-only consumer passed. |
| Release preparation | All 16 package lists and metadata passed. The sorter ignores test-only edges and rejects real cycles before producing an order. No package was uploaded. |
| Apps, Skills and Events integration and unit tests | 135 passes across three runs with neither role, client only and server only. Counts include repeated tests. |
| Conformance on 2025-11-25 and 2026-07-28 | 232 server checks and 702 client checks passed. These are raw successful checks across revisions. The pinned client fixture applies the repository's corrections. |
| Rust SDK interoperability | Eight tests passed against rmcp 3.13.0 including both directions for June 2025 |
| Portability | Rust 1.95 workspace check excluding codegen, wasm32 checks with and without defaults for core and protocol, and native no-default foundation tests passed |
| Dependencies | Six Rust lockfiles scanned against RustSec and the crates.io index. Workspace cargo-deny and cargo-machete checks passed. |

The unmodified client harness recorded 701 passing checks, two inventory
skips and zero failures. The corrected fixture recorded 702 passes without
skips. Eight TypeScript, Python and Go tests passed with peers required.
The [current performance run](PERFORMANCE.md#december-11-validation-run)
includes a short soak, a load comparison during builds and a separate
64-caller run without concurrent builds. The large p99 gap did not repeat.

The [extension checks](../crates/turbomcp-wire-check/schema/README.md)
caught a zero page size accepted by both Events peers. The Rust API now
requires a positive limit when supplied. Task handles use the extension's
creation schema. The facade exercises both ends of in-memory extension calls.
Independent extension implementations remain a separate interoperability gate.

### Dependency decisions

- JSON Schema validation moved to 0.65 with network and filesystem resolution
  still disabled. Three unused dev dependencies were removed. Apps, Skills
  and Events now select implementation dependencies by role. Apps and Skills
  integration tests no longer require the server when it is disabled.
- Events exposes its compiled schema validators without either runtime role.
- Kept `anstyle-query` 1.1.5, `anstyle-wincon` 3.0.11 and `console` 0.16.6
  in the main lockfile. Newer patches introduced duplicate Windows bindings
  rejected by the workspace policy. Recheck when the dependency trees converge.
  `crypto-common` also requires an exact `generic-array` version. The code
  generator's older schemars and typify pair has a separate migration cost.
- The historical performance comparison used rmcp 3.11.0. Updating the test
  peer does not update those measurements.

## Crates in dependency order

Each row describes the contract to preserve and the next improvement worth
funding. Suggested tests are additional work unless the evidence above says
they ran. The prefix `turbomcp-` is omitted for supporting crates.

| Crate | Contract and next step |
| --- | --- |
| core | Keep the portable JSON-RPC model and schema work limits together. The shared codec corpus passed on ARM. Retain equivalent x86 coverage in CI. |
| codegen | Review generated public type diffs with every schema or typify change. Keep generator dependencies out of consumer builds. |
| macros | The renamed facade fixture now covers tool headers, completions and lifecycle hooks. Keep the missing-facade diagnostic test independent of the macro crate’s own dev dependencies. |
| protocol | Keep exhaustive conversions. Add independent 2025-06-18 fixtures for lossy field projection, including explicit nulls. |
| service | Keep admission and cancellation policy shared across transports. Exercise graceful drain with blocked writes and mixed control traffic in a long-running test. |
| wire-check | The schema checker validates unknown extension methods only at envelope level. Keep pinned extension schemas synchronized with upstream. |
| server | Keep capability discovery and invocation aligned. Test visibility changes during pagination and reconnects against a real shared backend. |
| client | Preserve request cancellation and bounded pagination. Measure outstanding requests, retained cache data and queue depth during reconnect storms. |
| auth | Test issuer rotation, clock skew and simultaneous refresh across processes with a managed identity provider. Keep credentials out of wire metadata. |
| transport-http | Run streaming, replay and connection drain behind a real TLS reverse proxy with buffering and idle timeouts varied. |
| telemetry | Verify trace continuity and bounded metric cardinality through an external collector with many tenants. Include exporter outage recovery. |
| ext-tasks | Exercise the same durable backend across worker restart, cancellation and expiration for both task protocols. |
| ext-apps | Require a host implementation to test MIME negotiation, visibility, CSP and permissions. Document the host's iframe responsibilities. |
| ext-skills | Compare manifest and digest behavior against another implementation for both static and dynamic catalogs. |
| ext-events | Exercise poll, push and signed webhook delivery with an independent peer, slow receivers, truncated replay and renewal. Measure retained bytes as well as item count. |
| proxy | Measure per-principal upstream pool growth and teardown under churn. Verify cancellation and partial upstream outages across transports. |
| turbomcp | Keep the facade as the primary onboarding path. Keep the [standalone consumer matrix](CRATES.md) aligned with each new role. |
| cli | Exercise configuration migration, signal handling and child cleanup on each release OS. Keep exit codes stable for automation. |

## Release evidence still needed

1. **Compatibility.** Retain the June 2025 peer checks and add independent
   conformance scoring when that revision has a supported harness.
2. **Reliability.** Repeat the historical soak on the actual release candidate.
   Include cancellation storms, a stalled subscriber, identity rotation, proxy
   reconnects and shutdown. Record peak and post-drain memory, open descriptors,
   pending work, error rates and p99 latencies against a declared workload.
3. **Performance.** Profile the [pipe comparison](PERFORMANCE.md) across repeated
   runs. The 2025 revision still showed higher p99 at 64 callers.
4. **Scope.** Keep Apps, Skills and Events opt-in while their independent
   interoperability and security reviews are outstanding. Use the existing
   [release checklist](../scripts/RELEASE_CHECKLIST.md) for the stable surface.
