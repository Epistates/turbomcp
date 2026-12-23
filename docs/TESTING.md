# Critical behavior and test coverage

Use behavioral regressions and independent peers together. Passing TurboMCP
client/server tests alone does not establish MCP compliance. Supported revisions
are 2025-06-18, 2025-11-25, and 2026-07-28. The rmcp suite exercises all
three in both directions. The external conformance harness scores the latter two.

The client also connects to `2025-03-26` and `2024-11-05` servers. `turbomcp-client`'s
`older_servers` tests drive it against scripted servers on both, with every frame it
sends checked against that revision's schema, and `schema_instances` round-trips every
definition of both schemas through the generated types.

| Critical area | Executable evidence |
| --- | --- |
| JSON-RPC malformed envelopes and null response fidelity | core `jsonrpc` unit tests, codec tests, codec/differential fuzz targets |
| Pagination, visibility, schema enforcement, lookup failures | facade `audit_regressions`, `macro_server`, server capability/composition tests |
| Dynamic metadata and header mirrors | facade `mcp_header`, `response_cache`, server dispatcher tests |
| Cancellation, pending-request cleanup, overload and shutdown | facade `audit_regressions`, `client_robustness`, service `serve_concurrency` |
| HTTP auth, cross-principal sessions, rate limits, origin/host | HTTP `auth_http`, `post_sse`, transport unit tests |
| Trusted proxy chain and malformed boundaries | HTTP `client_ip_*` unit tests |
| JWT nbf, JWKS coalescing/backoff, OAuth URLs and PKCE | auth `audit_security`, `oauth_flow`, network policy unit tests |
| Public OAuth concurrent authorization, stale challenges, refresh rotation and shared refresh failure | facade `oauth_coordination` (24 concurrent callers) |
| Stateful and stateless task ownership/cancellation | server `legacy_tasks`, ext-tasks `augmentation`, facade `ext_tasks` |
| MRTR argument/principal binding, elicitation and subscriptions | server `mrtr`, facade `client_elicitation*`, `client_subscriptions` |
| Renamed macro dependencies and metadata isolation | `renamed_dependency` fixture, facade `macro_server` |
| Extension payloads | [Pinned schemas](../crates/turbomcp-wire-check/schema/README.md), checked transports in the facade extension suite and invalid frames in `wire-check` |
| Standalone feature isolation | `just consumers` compiles the [documented expressions](CRATES.md) and `just feature-contract` verifies dependency exclusions |
| Independent peers | strict conformance inventories; excluded interop suite: rmcp (tools, resources, prompts), TypeScript/Python/Go (tools), TypeScript (elicitation, progress, cancellation) |

Run `just test` for the local aggregate gate, then excluded conformance and
interop suites. CI has additional MSRV/platform/feature checks. `just docs-links`
checks local Markdown file destinations; it does not validate remote URLs,
anchors, or compile Markdown examples. Executable crate doctests and examples
provide the compile checks.

Conformance failure baselines are empty. The corrected client fixture gate and
unmodified server gate have zero skips or warnings. The unmodified upstream
client mode retains two modern-header skips and has zero warnings. See
[fixture corrections](../crates/turbomcp-conformance/fixtures/README.md). The
`client_sse_resume` regressions additionally cover concurrent replay cursors,
retry timing, auth/session headers, no repeated POST, and cancellation during
backoff. Finite conformance
and regression tests are not blanket certification; see the [benchmark guide](../benches/README.md)
for performance methodology and remaining evidence.

The gateway and the `turbomcp` command have suites of their own: the
facade's `proxy` suite (connection keying and pooling, transports, URI
templates, token exchange) and `crates/turbomcp-cli/tests/cli.rs`, which runs
the built binary (exit codes, configuration refusals, strict startup,
shutdown on `SIGTERM`). The unpublished code generator has a CLI, tested by
regenerating all five schemas with `just codegen-check`. Shell publication
entry points are dry-run by default and share the justfile's package order
and failure handling.

## Legacy batch coverage

The `client_http_resilience` tests send the same arrays over stdio, JSON
POST and SSE POST before negotiation, on `2025-03-26`, and on `2025-11-25`.
They cover mixed members, malformed and empty arrays, invalid whitespace,
concurrent calls and unsolicited responses on the standalone GET stream.
The `older_servers` suite drives the client actor against a scripted peer.
See the [client policy](../crates/turbomcp-client/README.md#legacy-batches).

The parser stores up to 1,024 ranges (16 KiB of range data on 64-bit
targets). It validates the array before decoding the original member slices
on demand. The public `decode_batch` convenience API collects the decoded
members. The transports use the range iterator directly.

To reproduce the memory check, run `cargo test --locked -p turbomcp-core
--test batch_memory --no-run`. Run the printed test binary in a fresh
process per case with `TURBOMCP_BATCH_MAX_FRAME=1` and `--exact <case>`.
Peak resident memory on macOS arm64 in an unoptimized test build on
December 23, 2026, measured with `wait4` at the 64 MiB default frame size,
was as follows.

| Case | Payload | Peak RSS |
| --- | --- | ---: |
| `one_large_member` | One notification with a large string | 130.8 MiB |
| `maximum_members` | 1,024 notifications with equal-sized strings | 67.1 MiB |
| `many_small_members` | A dense array of zeros rejected at the member limit | 66.7 MiB |

This measures the shared framing and serde_json decoding loop with the
input resident and each decoded value dropped before the next. Nested
values and escaped strings may cost more. The results exclude network
buffers, HTTP channel backlog, concurrent POSTs and application retention.
