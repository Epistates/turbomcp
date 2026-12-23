# TurboMCP v4 release audit

December 23, 2026 · Starting commit `805c7682` · 4.0.0-rc.2 plus working changes

## Release recommendation

Keep the release candidate designation until the exact publication commit
passes the [checklist](../scripts/RELEASE_CHECKLIST.md). The changes below
affect resource limits and wire handling. See [migration notes](../CHANGELOG.md#upgrading-from-400-rc2).
Apps, Events and Skills remain outside the GA commitment described in the
[roadmap](../ROADMAP.md).

## Follow-up implementation

1. **Task storage across tenants.** [TaskStore](../crates/turbomcp-server/src/tasks.rs)
   now accounts for caller-provided errors, status messages, input requests
   and key history alongside outcomes. Account and global quotas apply to
   active and settled tasks. Settlement trims the account's retained count.
   Tests cover concurrent owners, cancellation, expiry, eviction and a shared
   store serving both task protocols. Fixed internal diagnostics, metadata
   and caller copies are outside the serialized payload limits.
2. **Legacy client batches.** The [line transport](../crates/turbomcp-service/src/io.rs)
   and [HTTP pump](../crates/turbomcp-transport-http/src/client/pump.rs) use
   [shared framing](../crates/turbomcp-core/src/codec.rs) on negotiated
   `2025-03-26`. They validate array syntax and the 1,024-member limit
   before yielding a member. Decoding from the original slices preserves
   duplicate-field detection. Tests cover mixed members, empty and oversized
   batches, negotiation and response ownership. See [memory tests](../crates/turbomcp-core/tests/batch_memory.rs).
3. **Events backpressure.** [Push streams](../crates/turbomcp-ext-events/src/server/push.rs)
   have independent live queues bounded by count and compact JSON bytes.
   Sources run per stream. Overflow terminates that stream. Replay reads
   one occurrence at a time and detects lost history. Tests cover stalled
   readers, cancellation, replay under pressure and a healthy concurrent
   subscriber. See [buffering limits](../crates/turbomcp-ext-events/README.md).
4. **Skills publication.** [Directory snapshots](../crates/turbomcp-ext-skills/src/catalog.rs)
   now serve only files under regular skill markers by default. Traversal
   bounds file count, directory count and depth. Reads enforce both a global
   byte budget and the outermost skill's limit. Nested skills count once
   globally. Tests cover sparse files, prefix collisions, nested markers,
   symlinks and opting into extra files. The source tree must remain stable
   while the catalog is built.
5. **Concurrent performance.** Clients defer timeout watch subscriptions
   until needed and avoid idle watch updates. HTTP servers borrow protocol
   version strings and validate both required Accept types in one pass.
   The [load test](../crates/turbomcp-interop/tests/load.rs) now alternates
   SDK order across trials. [Separate diagnostics](../crates/turbomcp-interop/tests/http_profile.rs)
   sample client admission and queue delay, JSON encoding and TCP accepts.
   The [manual matrix](../.github/workflows/release-performance.yml) runs
   those measurements on Linux, macOS and Windows.

## Crate review

The review combined targeted source inspection, documentation checks and
executable tests. Each row distinguishes the area reviewed from the work
still needed for production evidence.

| Crate | Finding or change | Next evidence |
| --- | --- | --- |
| turbomcp-core | Added bounded batch indexing and frame-limit memory tests. | Compare allocation and depth limits across both codecs. |
| turbomcp-protocol | Five generated revisions support three server and five client revisions. | Capture independent legacy peer fixtures for lossy conversions. |
| turbomcp-codegen | Corrected schema normalization commentary. | Regenerate from the pinned schema in CI. |
| turbomcp-wire-check | Older schemas needed separate envelope and method validation. Added negative tests. | Check each newly pinned schema for method coverage. |
| turbomcp-service | Stdio batch handling requires a negotiated revision. | Measure drain under slow writers. |
| turbomcp-server | Moved outcome copies outside the task store lock. | Measure lock contention with large results. |
| turbomcp-client | Charged cache keys and guarded outstanding fills on invalidation. | Measure peak memory during cursor churn and reconnects. |
| turbomcp-transport-http | Corrected role feature and TLS documentation. | Compare streaming and replay through a buffering reverse proxy. |
| turbomcp-auth | Corrected introspection configuration examples. | Exercise issuer rotation and revocation with an independent provider. |
| turbomcp-macros | Extended the renamed consumer to derive structured output using facade exports. | Keep diagnostics and minimal builds in CI. |
| turbomcp | Clarified error handling, schema projection and transport features. | Keep the [standalone examples](CRATES.md) in sync with role changes. |
| turbomcp-ext-tasks | Reviewed task policy and storage boundaries. | Test worker restart and cancellation on a durable backend. |
| turbomcp-ext-apps | App visibility filters listings. Call authorization remains separate. | Test direct calls against host policy and verify host sandboxing. |
| turbomcp-ext-skills | Bounded snapshot reads and limited default publication to skill trees. | Measure peak memory of deeply nested manifests. |
| turbomcp-ext-events | Bounded server push by item count and bytes. | Run slow-reader and replay tests with a separate peer. |
| turbomcp-telemetry | Reviewed feature selection and exporter setup. | Measure cardinality and recovery during collector downtime. |
| turbomcp-proxy | Clarified upstream transport defaults. | Track pool size and cleanup under principal churn. |
| turbomcp-cli | Bounded configuration and bearer reads and added boundary coverage. | Exercise file, pipe and child cleanup on each release OS. |
| turbomcp-conformance | Reviewed pinned harness, strict mode and separate client inventories. | Keep corrected and original upstream results separate. |
| turbomcp-interop | Ran strict peer tests, release parity and two load orders. | Compare repeated trials across release platforms. |

## Initial RC.2 audit checks

Results before the five follow-up changes, on macOS 27.2.1 arm64, Rust 1.100.1, with locked dependencies
for the workspace and peer suites.

| Check | Result |
| --- | --- |
| Workspace with all features | 1,833 passed, zero failed. The four-hour soak and a Tasks pseudocode example were ignored. |
| Standalone builds | All 22 documented consumers, renamed facade fixture, missing-facade diagnostic, CLI help and `just feature-contract` passed. |
| Quality | Formatting, all-target Clippy, rustdoc with warnings denied and maintained local Markdown links passed. |
| Schema drift | Regenerated all five wire modules and registries in temporary storage. They and the vendored schema JSON matched commit `024d5255eb4466ba4fab21e044b5ba84d6a79327` of the schema repository. |
| Packages and dependencies | 16 package lists and metadata passed. All six lockfiles resolved and passed the refreshed RustSec audit. All-feature cargo-deny checks for bans, licenses and sources passed. |
| Strict interop | Eight rmcp tests and eight TypeScript, Python and Go peer tests passed. |
| Strict conformance | 276 server checks and 702 corrected client checks passed with zero skips. Unmodified upstream client fixtures yielded 701 passes and two skips. All three runs had zero failures and warnings. See [fixture notes](../crates/turbomcp-conformance/fixtures/README.md). |

The package gate now checks exact runtime and build dependency pins and runs
in CI. The audit gate rejects registry errors even when the scanner returns
success. A stub scanner that printed an error and returned zero failed the
gate, a scanner exiting 42 propagated that status, and a relaxed sibling
requirement failed the publication order check.

Package lists establish what Cargo would include. They do not verify a
registry build. The performance runs compare SDKs and cannot isolate the
effects of these changes. See the follow-up verification below for the updated tree.

## Follow-up verification

- The locked all-feature workspace run passed 1,859 tests with zero failures.
  One illustrative Tasks snippet was ignored. The ignored soak ran separately.
  The final rerun confirmed the same counts. Strict Clippy,
  rustdoc, feature isolation and all 22 standalone examples passed.
- Strict interop and conformance repeated the initial counts. The Rust 1.95
  all-feature check passed with the code generator excluded as in CI. Core
  and protocol compiled with defaults enabled and disabled for wasm32,
  x86-64 Linux GNU, x86-64 Windows MSVC and x86-64 macOS. Native execution
  here was on macOS arm64. The multi-host workflow has not been dispatched.
- The hour-long `codec_decode` and `sonic_decode` runs completed 76,932,175
  and 31,425,916 cases respectively with no failure. These runs cover only
  those two targets.
- The [four-hour mixed HTTP soak](PERFORMANCE.md#mixed-http-soak) passed
  with zero errors. The [four-round comparison](PERFORMANCE.md#concurrent-calls)
  showed higher HTTP throughput at 64 than at 16 callers for both revisions.
  Concurrent pipe p99 remained higher than rmcp's. Follow up on queue delay
  across native hosts before making any general latency claim.

The soak exercised the HTTP implementation after the transport revisions.
The subsequent Skills marker cleanup has no role in the soak workload.
No package was published or tagged.
