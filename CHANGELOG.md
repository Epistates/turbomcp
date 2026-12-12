# Changelog

All notable changes to TurboMCP will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### 3.8.0-rc.1 candidate

This candidate requires Rust 1.95.0. It changes public Rust time types.
See the [migration guide](MIGRATION.md) before upgrading from 3.7.3.

#### Added

- The DPoP Redis backend supports TLS and Redis Cluster, independently or
  together. Use `rediss://`, `redis-cluster://` or `rediss-cluster://`.
  Cluster deployments use per-client hash tags and database zero.
- Added live replay-protection tests for all four Redis configurations,
  a stdio smoke and load harness, and a WASI build check.

#### Changed

- Replaced direct Chrono usage with Jiff. Public UTC timestamps and signed
  durations now use Jiff types. Session durations retain their existing
  seconds and nanoseconds representation. OAuth2 and Worker still depend on Chrono.
- Replaced the Redis client with Fred. Existing standalone keys and JSON
  remain compatible. The new script requires EVAL, EXISTS and PSETEX.
  See the [deployment notes](crates/turbomcp-dpop/README.md) before changing topology.
- The reference Docker image runs the stdio demo as an unprivileged user.
  Connect with `docker compose run --rm -T server`.
- Updated workspace dependencies and lockfiles. CI shares fuzz builds,
  runs workspace tests once and caches compiled dependencies.

#### Fixed

- Initialization rejects missing or malformed protocol versions and
  capabilities with invalid params. Unknown string versions still negotiate.
- Removed request ID and initialization payload clones from the shared router.
- The demo reports integer overflow as an error.

#### Security

- Switched the optional YubiHSM backend to yubihsm2 and removed the
  RUSTSEC-2026-0387 exception. New device labels fit the 40-byte limit.
- Redis claims a nonce and token ID in a single Lua script so concurrent
  claims cannot interleave. Secure Redis URLs require TLS.

## [3.7.3] - 2026-12-07

A security patch: one crafted message could abort a TurboMCP server.
TurboMCP now requires the `serde_json` release that fixes it
(RUSTSEC-2026-0650) and RUSTSEC-2026-0649.

### Security

- **One message could abort a server.** `serde_json` before 1.0.157 let
  `RawValue` wrappers nested inside one another get past its depth limit
  of 128 ([RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650)).
  TurboMCP enables `serde_json`'s `raw_value` feature, and every transport
  parses each incoming message with it, so a single crafted message from a
  client (on stdio, TCP, Unix sockets, WebSocket or HTTP) overflowed the
  stack and aborted the whole process, with every session it served.
  TurboMCP now requires 1.0.157, which refuses such a message as invalid
  JSON.
- **The same release fixes RUSTSEC-2026-0649.** Versions 1.0.131 to 1.0.156
  let a `RawValue` deserialized from a `Map` hold more than one JSON value,
  which can inject fields into the document it is written into
  ([RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649)).
  TurboMCP's own `RawValue` use parses from bytes, which isn't affected;
  code of yours that deserializes a `RawValue` from a `Value` or `Map` was.

## [3.7.2] - 2026-11-30

A security patch: a web page could run a local server's tools. Any page can
make a browser send an HTTP request to a port on the same machine, and two
of a server's transports let one through.

### Security

- **A TCP connection whose first line isn't JSON is closed without an
  answer.** The server's TCP transport answered a line it couldn't parse
  with `-32700` and read on, and `turbomcp-tcp` skipped one, so a page's
  `fetch` to the port ran each line of the request's body as MCP:
  `initialize`, then any tool call. The page can't read the replies, but a
  call that writes or deletes doesn't need them. An HTTP request line is
  never JSON, so the connection now ends before the body is read.
  `turbomcp-tcp` closes it whatever `strict_mode` says. Lines after the
  first JSON one are handled as before.
- **No localhost origin is trusted by default.** `OriginValidationConfig`,
  `OriginConfig` and `StreamableHttpConfigBuilder` admitted a page on any
  `localhost`, `127.0.0.1` or `[::1]` origin, whatever its port. A page on
  another local port (a dev server, another app's page, or an XSS in
  either) could call the HTTP endpoint and open the WebSocket, and a
  WebSocket has no CORS to stop it reading the replies. All three now
  default to `allow_localhost = false`. A client that sends no `Origin`,
  which isn't a browser, is admitted from loopback as before.

### Upgrading

- A browser client served from a localhost origin, a page the server serves
  itself included, now gets `403`. Add its exact origin with
  `ServerBuilder::with_allowed_origin("http://localhost:5173")` (or
  `ServerConfig::builder().allow_origin(...)`), or bring back the old
  behavior with `allow_localhost_origins(true)`.

## [3.7.1] - 2026-11-22

A security patch: a server could crash a TurboMCP HTTP client. `url` before
2.5.9 overflowed the stack in `Url::origin()` on a URL with deeply nested
`blob:` prefixes (RUSTSEC-2026-0592), and the client took the origin of URLs
a server chooses.

### Security

- **Every crate requires `url` 2.5.9**, so no lockfile can resolve an
  affected release.
- **The HTTP client refuses a URL that isn't HTTP(S) before taking its
  origin.** A legacy SSE `endpoint` event naming one is refused, and so is a
  redirect to one on a client carrying a bearer token. Both points took the
  origin of a URL the server chose: the event's URI, and the redirect's
  `Location`.

## [3.7.0] - 2026-11-19

Every dependency moves to its latest release that builds on Rust 1.89, the
minimum supported version. Two changes reach users. `tokio` 1.54 is now the
minimum, so a lockfile can no longer resolve a release affected by
RUSTSEC-2026-0386. And `jsonwebtoken` 12 is a breaking change for anyone who
also depends on `jsonwebtoken`, because its types appear in public signatures.

### Changed

- **`jsonwebtoken` 11 → 12 in public signatures.**
  `JwtValidationResult::algorithm` and `JwtValidator::with_algorithms`
  (`turbomcp-auth`), the `helpers` module of `turbomcp-dpop`
  (`algorithm_to_jwt`, `jwt_to_algorithm`, `private_key_to_encoding_key`,
  `public_key_to_jwk`, `jwk_to_decoding_key`), and
  `ProxyAuthConfig::with_algorithm` (`turbomcp-proxy`) take or return
  `jsonwebtoken` types. *Breaking if your crate also depends on
  `jsonwebtoken`*: bump it to `12`, otherwise the two `Algorithm`s are
  different types and won't unify. `cargo semver-checks` doesn't flag a
  public dependency's major version, so it passes this release.
- **Token validation is stricter**, from `jsonwebtoken` 12. A token whose
  `crit` header names an extension it doesn't understand is refused, the
  remaining type confusion in `sub`, `iss` and `aud` is closed, and an empty
  HMAC key is refused.
- **`turbomcp-proxy serve` refuses an empty `--jwt-secret` at startup.** With
  `jsonwebtoken` 11 an empty key verified tokens that anyone could mint; with
  12 the proxy would have started and then rejected every token.
  `JwtSigner` with an empty secret now fails to sign, with an error.

### Security

- **`tokio` 1.54 or later is required** (was 1.53). RUSTSEC-2026-0386:
  `AsyncFd::new` and related constructors violate I/O safety, fixed in
  1.53.3. The old floor let a downstream lockfile resolve 1.53.0 to 1.53.2,
  and this repository's own lockfile held 1.53.1.
- **The lockfile moves past five more advisories:** `rustls` 0.23.46
  (RUSTSEC-2026-0346, -0347 and -0348), `crypto-bigint` 0.7.11
  (RUSTSEC-2026-0387), `ctutils` 0.4.8 (RUSTSEC-2026-0385), and
  `pulldown-cmark` 0.13.6 (RUSTSEC-2026-0414 and -0433, build time only,
  through `prost-build`). They're transitive, so the lockfile fixes this
  repository's builds and the `--locked` installs of `turbomcp-cli` and
  `turbomcp-proxy`. A downstream build picks them up with `cargo update`.
- **Two advisories remain, recorded in `deny.toml`.** `crypto-bigint` 0.5.5
  (RUSTSEC-2026-0387) still arrives through `yubihsm` 0.42, behind
  `turbomcp-dpop`'s `hsm-yubico` feature, and `yubihsm` hasn't released since
  2023-08. `chrono` is flagged unmaintained (RUSTSEC-2026-0543), and its
  `DateTime` is in public 3.x types, so replacing it would break them.

### Dependencies

- Compatible updates, with each manifest's floor raised to the version the
  lockfile tests: `tokio` 1.54, `tokio-util` 0.7.20, `serde_json` 1.0.154,
  `sonic-rs` 0.5.12, `schemars` 1.2.3, `thiserror` 2.0.21, `clap` 4.6.8,
  `uuid` 1.29, `bytes` 1.12.2, `serde_with` 3.24, `redis` 1.8.2, `asn1`
  0.24.2, `memmap2` 0.9.12, `brotli` 9.1.3, `wasm-bindgen` 0.2.130, and
  `js-sys` and `web-sys` 0.3.107.
- `nix` 0.31 → 0.32, for `turbomcp-transport`'s child-process shutdown. It
  isn't in any public signature.
- `turbomcp-transport`'s `metrics` and `test-utils` features no longer pull
  in the `metrics` and `wiremock` crates, which no library code used. Both
  features stay; `test-utils` still gates the `wiremock`-backed HTTP client
  tests, which now take it as a dev-dependency.
- Held back by the Rust 1.89 minimum: `parking_lot` 0.13 needs Rust 1.95
  (and `governor`, `moka` and `crossterm` still use 0.12), and `worker`
  stays on 0.8.6 because 0.8.7 and 0.9 need Rust 1.91. The lockfile also
  keeps `scheduled-thread-pool` (through `r2d2`, for `turbomcp-dpop`'s
  `hsm-pkcs11` feature) at 0.2.7, since 0.2.8 needs `parking_lot` 0.13.

### Internal

- CI actions are on their latest majors and pinned to commits:
  `actions/checkout` 7.0.1, `actions/cache` 6.1.0, `actions/upload-artifact`
  7.0.2, `codecov/codecov-action` 7.1.1, `taiki-e/install-action` 2.90.3, and
  `dtolnay/rust-toolchain`.
- Tests use `serial_test` 4 and `proptest` 1.12. `serial_test` 4 needs Rust
  1.93, so running the test suite does too; building the crates still needs
  only 1.89. The fuzz crate's lockfile is refreshed.
- `[workspace.dependencies]` drops eight entries no crate used (`turbomcp`,
  `turbomcp-cli`, `turbomcp-grpc`, `turbomcp-macros`, `turbomcp-openapi`,
  `turbomcp-proxy`, `turbomcp-telemetry` and `turbomcp-wasm`), which Rust
  1.100's cargo now warns about.
- `deny.toml` allows `tiny-keccak`'s CC0-1.0 license. It arrives through
  `config`, in `turbomcp-cli`.
- The workspace uses `resolver = "3"`, which prefers dependency versions
  that build on the workspace's Rust 1.89, so `cargo update` no longer pulls
  in releases the MSRV job rejects. It doesn't change feature resolution, and
  it applies only to this repository's lockfile.

## [3.6.0] - 2026-09-30

`Client::connect_tcp` failed against every server in 3.5.0: the TCP client
registered its connection in a task that hadn't run yet when `initialize` went
out (#60). Nothing ran a real client against a real server over TCP, so nothing
caught it. A new end-to-end test now does, over TCP, Unix, HTTP and WebSocket.

A diligence pass before this release found more. Four bugs came in with 3.5.0
itself: the authorization fetchers stopped applying their configured timeout
and user agent, the client sent `tasks/cancel` to servers that never offered
it, a request could run twice when its session expired mid-stream, and stdio
reported a message size limit it no longer enforced. Six were older, among them
TCP and Unix transports that dropped messages under load while reporting
success, a Prometheus exporter that never listened, WASM prompts with arguments
that didn't compile, and an HTTP graceful shutdown that ran backwards. Three
security gaps are closed: `JwksClient` was open to DNS rebinding, an SSRF
policy that allowed redirects followed them anywhere, and a child process
could exhaust its parent's memory.

The dependency tree is also smaller. Dependencies no code used are gone, one
of each pair of SIMD JSON libraries, TLS providers and WebSocket stacks was
dropped, `ring` is no longer compiled at all, and a default build compiles 175
crates instead of 199; see *Dependencies*.

Two changes can break a build, both small and both listed under *Changed*:
`turbomcp-dpop` drops its `From<ring::error::Unspecified>` impl, and
`turbomcp-server`'s `websocket` feature stops enabling the WebSocket client.
Otherwise no public API changed and no feature was removed.

### Added

- **`turbomcp_transport_traits::codec`** (feature `codec`): `BoundedLines`, the
  size-limited newline framing that skips an oversized line instead of ending
  the stream, and its `Line` frame type. The stdio, TCP and Unix transports
  each carried an identical private copy; they now share this one.

### Changed

- **`turbomcp-dpop` no longer depends on `ring`**, so no build compiles it:
  every other crypto path already used `aws-lc-rs`. The crate never called
  `ring`; the dependency existed for `impl From<ring::error::Unspecified> for
  DpopError`, which is removed. Code that converted a `ring` error into a
  `DpopError` with `?` has to map it explicitly.
- **`turbomcp-server`'s `websocket` feature no longer enables the WebSocket
  client transport** (`turbomcp-transport/websocket`). The server never used
  it, so a server-only WebSocket build no longer compiles a client. Enable
  `turbomcp-transport/websocket` yourself if you relied on it; the `turbomcp`
  crate's `websocket` feature still enables both.

### Fixed

- **A TCP client couldn't send until its connection task had run.**
  `TcpTransport`'s client `connect` registered the connection from inside the
  task it spawned to handle it, so a `send` straight after `connect` found no
  connection and failed with "No active TCP connections". `Client::connect_tcp`
  sends `initialize` exactly then, so it failed against every server, on every
  runtime that didn't happen to schedule the task first. The connection is now
  registered before `connect` returns. The server side registers accepted
  connections the same way, so the connection limit counts a connection from
  the moment it's accepted.
- **`FetcherConfig`'s timeout and user agent were ignored again** (regressed in
  3.5.0). The authorization-server discovery and client-metadata fetchers moved
  onto the SSRF validator's DNS-pinned client, which carried the SSRF policy's
  timeout and no user agent. Both are set on each request again.
- **`OAuth2Client::client_credentials_flow` sent no `resource` parameter.**
  3.5.0 added RFC 8707 resource indicators to the authorization-code, code
  exchange and refresh requests, as MCP's authorization spec requires, and
  missed this grant. An authorization server that sets a token's audience from
  `resource` issued a token the MCP server could then reject.
- **The client sent `tasks/cancel` to servers that never offered it.** 3.5.0
  began cancelling the task an abandoned task-augmented call creates, without
  checking that the server declared `tasks.cancel`, and `Client::cancel_task`
  never checked either. Without the capability an abandoned task is now left
  to run, and `cancel_task` fails without sending anything, as the other
  capability-gated calls do.
- **A request could run twice after its session expired.** When the server
  answered 404 while the client was resuming a request's SSE stream, the
  transport reported the session as expired, and the client started a new
  session and sent the request again, though the server had already received
  it and may have run it. That request now fails with `ConnectionLost`, and the
  expiry is reported to the next request instead, before it is sent, so the
  new session is still started automatically. A 404 on the POST itself, which
  the server never ran, is still retried.
- **`StdioTransport` reported a 1 MiB maximum message size while accepting
  10 MiB.** 3.5.0 made it enforce the configured inbound limit
  (`limits.max_response_size`, 10 MiB by default) and left the reported
  `capabilities().max_message_size` at 1 MiB. It now reports the limit it
  enforces, as the TCP and Unix transports do.
- **A WASM `#[prompt]` that took arguments didn't compile.** The generated
  registration wrapped the arguments type in a second `Option`, so the
  documented `args: Option<T>` failed with a type mismatch, and so did a bare
  `T`. `Option<T>` now works; a bare `T` gets an error saying to take
  `Option<T>`, since a client may call a prompt without arguments.
- **`TelemetryConfig::prometheus_port` started no listener.** The exporter
  called `install_recorder`, which installs the recorder and nothing else, so
  scrapes were refused while the log said the endpoint had started, and
  histogram upkeep never ran. The listener now runs on the current Tokio
  runtime, or on a thread of its own outside one. The exporter answers on any
  path, so `prometheus_path` is informational; its docs now say so.
- **`turbomcp-transport-streamable` answered an expired or terminated session
  with 410.** The Streamable HTTP spec requires 404, which is the status a
  client starts a new session on; this crate's own HTTP client treated a 410
  as a failed connection. `StreamableError::SessionExpired` and
  `SessionTerminated` now convert to 404, like `SessionNotFound`.
- **The TCP and Unix transports dropped messages when a peer fell behind.**
  `send` queued each message without waiting and, once a connection's queue
  of 100 was full, logged a warning, dropped the message and returned `Ok`.
  The request it carried then waited for a response that could never come.
  The readers did the same with incoming messages. Both now wait for room, so
  a slow peer slows the sender down instead, and a `send` that reaches no
  connection returns an error.
- **HTTP graceful shutdown ran backwards.** On SIGINT or SIGTERM, the
  `with_graceful_shutdown` duration was spent *before* shutdown began, capped
  at 60 seconds, with the server still accepting connections; the drain that
  followed had no deadline, and a client holding a listening GET stream kept it
  open indefinitely. Now the server stops accepting connections at once, ends
  listening GET streams, and waits up to the configured duration for in-flight
  requests. Without a duration it waits for them however long they take, as
  before.

### Security

- **`JwksClient` with an SSRF validator could be steered by DNS rebinding.**
  It validated the JWKS URI and then let its own client resolve the host again
  to connect, the gap 3.5.0 closed for the discovery and client-metadata
  fetchers. It now connects to the address the validator checked, and still
  never follows a redirect. Its 64 KB response limit was also only checked
  after the whole body had been read into memory; it's now enforced as the body
  arrives.
- **`ChildProcessTransport` buffered a child's stdout line in full before
  checking its size**, so a child that wrote without newlines grew the parent's
  memory without bound. Lines are now read holding at most
  `max_message_size` bytes; an oversized response is still answered with an
  error for its id, found in the first 4 KiB of the line. A line that isn't
  UTF-8 is now skipped instead of ending the reader.
- **`SsrfPolicy { allow_redirects: true, .. }` followed redirects anywhere.**
  The client from `SsrfValidator::create_pinned_client` checked only the first
  URL, then followed up to `max_redirects` hops to any host, including private
  and cloud-metadata addresses the policy refuses. Each hop is now validated
  against the same policy, its host resolved and every address checked, before
  it is followed. Redirects are off by default, and the JWKS client never
  follows them.

### Documentation

- **`ClientBuilder::with_max_retries` and `with_retry_delay` only affect
  `build_resilient`.** `build` and `build_sync` never retry, and the
  `ClientBuilder` example set both and then called `build`. The methods and the
  `ConnectionConfig` fields now say so, and the example calls `build_resilient`.

### Dependencies

A default `turbomcp` build now compiles 175 crates instead of 199, a `full`
build 295 instead of 319, a default `turbomcp-client` build 164 instead of 235,
and the whole workspace 542 instead of 608. Crates present at more than one
version went from 43 to 36; what remains comes from upstream crates (`oauth2`
still on the older RustCrypto and `rand` generations, `reqwest` 0.13 on
`tower-http` 0.6, `dashmap` on an older `hashbrown`). No feature was removed:
where a dependency that no code used had defined a feature, the feature stays
and enables nothing.

- **Removed dependencies no code used.** `turbomcp-client` depended on
  `reqwest`, `chrono` and `uuid`; `turbomcp-macros`, a proc-macro crate, on
  `axum`, `tokio`, `turbomcp-transport`, `turbomcp-protocol`, `schemars` and
  `serde`, all compiled a second time for the host; `turbomcp-proxy`'s `rest`
  feature on `utoipa` and `utoipa-swagger-ui`; and `turbomcp-wasm` on the whole
  native `turbomcp` crate. Twelve other crates lost one or more unused
  dependencies.
- **One SIMD JSON library instead of two.** `turbomcp-protocol`'s default
  `simd` feature built both `simd-json` and `sonic-rs`. The `SimdJson`
  serialization format now parses with `sonic-rs`, which the rest of the SIMD
  paths already used; `simd-json` is gone.
- **One crypto provider instead of two.** `turbomcp-grpc`'s default `tls`
  feature built tonic's rustls on `ring`, while `reqwest` and `jsonwebtoken`
  build on `aws-lc-rs`, so both were compiled. It now uses `tonic/tls-aws-lc`,
  and with `turbomcp-dpop`'s `ring` dependency gone (see *Changed*), no build
  compiles `ring`.
- **No response decompression.** The HTTP client's `reqwest` built brotli and
  gzip decoders for responses MCP servers rarely compress; without them it
  sends no `Accept-Encoding`, so servers answer uncompressed. The server's
  `tower-http` built brotli and gzip encoders for a compression layer nothing
  installed.
- **No `rand` in a default build.** Retry jitter in `turbomcp-protocol` uses
  `fastrand`, as the other crates' jitter already did, and
  `turbomcp-transport`'s `generate_secure_token` reads the OS random source
  through `getrandom` (already in the build via `uuid`) instead of `rand`'s
  thread-local generator.
- **One `tungstenite` instead of two.** The WebSocket server accepted
  connections through axum's `ws` feature, which carries `tungstenite` 0.29,
  while the WebSocket client uses 0.30, so every WebSocket build compiled both,
  along with two `sha1`s. The server now performs the RFC 6455 handshake itself
  over hyper's upgrade and runs the connection on the same `tokio-tungstenite`
  as the client, with the same frame limits.
- **Latest majors of internal dependencies.** OpenTelemetry 0.33 with
  `tracing-opentelemetry` 0.34 in `turbomcp-telemetry`, and `nix` 0.31 in
  `turbomcp-transport`. None of their types appear in a public signature.

### Internal

- **Removed the workspace-root `tests/` directory.** The root manifest is a
  virtual workspace, so no cargo target ever compiled those 17 files; they were
  written against v2-era APIs that no longer exist. Every crate's own tests are
  unaffected. A new `transport_e2e` test runs a real client against a real
  server over TCP, Unix, HTTP and WebSocket; nothing did before, which is how
  the TCP client bug above shipped.
- **`Cargo.lock` refreshed** to the latest compatible versions, among them
  jsonwebtoken 11.1, http 1.5 and rand 0.10.3. `worker` stays on 0.8.6, since
  0.8.7 needs Rust 1.91 and the MSRV is 1.89. The lockfile only affects this
  repository's builds and the `--locked` installs of `turbomcp-cli` and
  `turbomcp-proxy`.

## [3.5.0] - 2026-09-25

A downstream team reported that a long-running handler could not report progress
on any transport we ship. Validating that claim found it half-right, and found
the real situation worse than described.

Two of their four assertions held. Nothing in the request path ever read
`params._meta.progressToken`, so the token a client sends to *ask* for progress
never reached a handler. And the WebSocket transport built its `RequestContext`
without an `McpSession`, so `sample`, `elicit_form`, `elicit_url`, and
`notify_client` all failed there. Their other two assertions did not hold: HTTP
does have a working bidirectional session — server-to-client traffic rides the
GET SSE stream, keyed by `Mcp-Session-Id` — and STDIO, TCP, Unix, and channel
were all wired correctly. WebSocket was the only hole.

Underneath sat a worse bug they had not found. The one progress helper we
shipped, `RichContextExt::report_progress`, used the *request id* as the progress
token. The specification is explicit that progress notifications "MUST only
reference tokens that were provided in an active request." So the SDK emitted
notifications carrying a token no client had issued, and emitted them even when
progress had never been requested. Not silence: non-conforming traffic that
looked like it was working.

That prompted a sweep of the rest of the protocol surface — elicitation,
sampling, roots, resources, prompts, completions, logging, ping, cancellation.
Most of it held up. Elicitation capability negotiation is correct down to the
backwards-compatibility rule that an empty `elicitation: {}` means form mode
only; sampling is current through 2025-11-25 including `tools` and
`toolChoice`; and the default `server_capabilities()` was scrupulously honest,
advertising nothing it could not serve. (Task-augmented sampling is refused; see
*Sampling*.)

But the sweep surfaced something structural. `#[server]` generated a *complete*
`impl McpHandler` with a fixed method set and no override hook, and no second
impl block is possible. Five of the trait's extension points were therefore
unreachable for every macro-built server — which is every server. Completions,
resource subscriptions, and logging were not merely undocumented; they were
impossible. This release opens them.

### Added

- **Progress reporting that follows the specification.** `RequestContext` gains
  `report_progress(progress, total, message)`, alongside `sample` and
  `elicit_*` where server-to-client work already lives. The router lifts
  `params._meta.progressToken` off *any* incoming request — once, centrally,
  rather than per-method or per-transport — and `progress_token()` /
  `wants_progress()` expose it.

  The method is a no-op returning `Ok(())` when the client sent no token, and
  when the transport has no session. Both are correct and both matter: progress
  is optional, and referencing a token that was never issued is forbidden. So
  handlers can call it unconditionally, and `wants_progress()` is there to skip
  expensive instrumentation when nobody is listening.

- **`RequestContext::list_roots`** asks the client which filesystem roots the
  server may work within. Our *client* has always answered `roots/list`; our
  server had no way to ask it. Gated on the client having declared the `roots`
  capability. Paired with **`McpHandler::on_roots_list_changed`**, dispatched on
  `notifications/roots/list_changed`, which the router previously dropped — so a
  server that caches roots can now invalidate that cache.

- **Five markers that open `#[server]`'s sealed extension points**:

  | Marker | Serves | Capability advertised |
  |---|---|---|
  | `#[completion]` | `completion/complete` | `completions` |
  | `#[subscribe]` | `resources/subscribe` | `resources.subscribe` |
  | `#[unsubscribe]` | `resources/unsubscribe` | — (required with `#[subscribe]`) |
  | `#[set_level]` | observes `logging/setLevel` | — (`logging` is always declared) |
  | `#[roots_changed]` | `notifications/roots/list_changed` | — (`roots` is a *client* capability) |

  Declaring one generates the override *and* flips the matching capability;
  omitting it keeps the trait default, which answers `capability_not_supported`,
  and leaves the capability unadvertised. The two move together by construction,
  so a server can never claim a capability it would then refuse to serve.
  `#[subscribe]` without `#[unsubscribe]` is a compile error: only the author
  knows how to undo a subscription, and a generated no-op would leave the
  server sending updates the client asked to stop. `logging` is declared by
  every server, since every server can log through its context; the router
  records the level, and `#[set_level]` is only for observing changes. A
  trailing `ctx: &RequestContext` is optional on all five.

- **WebSocket is bidirectional.** A per-connection session handle, mirroring the
  one in `line.rs`: handler tasks push onto a channel that the connection loop
  drains, so a handler awaiting `session.call()` never blocks the socket's read
  side. The receive loop now distinguishes a client's *response* to a
  server-initiated request from a new request, and correlates it back to the
  parked handler. Client capabilities are captured at `initialize`. This lands
  sampling, both elicitation modes, `list_roots`, and notifications on the one
  transport that had none.

- **`Json<T>` now advertises its `outputSchema`.** 3.4.0 made `Json<T>` populate
  `structuredContent`; the schema describing that content still had to be
  declared by hand with `#[tool(output_schema = T)]`, so clients had nothing to
  validate against. The schema is now inferred from the return type — `Json<T>`,
  `McpResult<Json<T>>`, and `Result<Json<T>, E>` — with an explicit
  `output_schema =` still winning where given.

  Declaring `outputSchema` is a promise: the spec requires a tool that declares
  one to return conforming `structuredContent`, and that field is typed
  `{ [key: string]: unknown }` on every wire this SDK speaks. So the declaration
  is gated on the schema describing an *object*, using the same test that
  decides whether `structuredContent` gets populated at all. A `Json<Vec<_>>`
  therefore advertises nothing and sends its data as text, rather than promising
  a shape the result is forbidden to deliver. The two decisions cannot diverge,
  and a test asserts exactly that across every return shape.

- **Typed notification helpers** on `RequestContext`:
  `notify_resource_updated(uri)`, `notify_tools_list_changed()`,
  `notify_resources_list_changed()`, and `notify_prompts_list_changed()`.
  `notify_resource_updated` in particular is the obligation `#[subscribe]` takes
  on — having accepted a subscription, a server has to emit the update — and
  writing that method string by hand was the only way to honour it.

- **`RequestContext::notify_elicitation_complete`** sends
  `notifications/elicitation/complete`, closing the URL-mode elicitation loop so
  a client can retry a request that failed with `URLElicitationRequiredError`.
  The client half is **`ElicitationCompleteHandler`**, registered via
  `set_elicitation_complete_handler`; the notification was previously dropped.

### Fixed

- **Progress notifications referenced a fabricated token.** `report_progress`
  derived the token from the request id rather than from the client's
  `_meta.progressToken`, violating the progress utility's central requirement
  and producing notifications a conforming client discards. See *Changed*.

- **Notifications emitted during a request could arrive after its response.**
  The transport loops polled completed responses ahead of outgoing session
  traffic, so a notification a handler sent *while running* could be written
  after the response that concluded it — which for progress would mean a
  notification arriving after completion. Outgoing session commands are now
  drained first on WebSocket and on the line transports (STDIO, TCP, Unix).

- **Client notifications never reached their handler on native transports.**
  `turbomcp-server` wraps the core router with its own, and both of its entry
  points — including `route_request_versioned`, the one transports use once
  initialize has completed, which is exactly when client notifications arrive —
  short-circuited notifications to an ack *before* delegating. So
  `on_roots_list_changed` fired only for WASM and direct `turbomcp-core` users.
  Dispatch now lives in one shared `turbomcp_core::router::dispatch_notification`
  that every router calls, so wiring a future hook cannot again reach some
  transports and not others.

- **`VisibilityLayer` and `CompositeHandler` silently dropped four handler
  methods.** Neither forwarded `complete`, `subscribe`, `unsubscribe`, or
  `set_log_level`, so wrapping a server in either disabled those features
  regardless of what the inner handler implemented. Latent before this release
  because no macro server could implement them; load-bearing now that they can.
  `VisibilityLayer` gates subscriptions by the same rule as reads, so
  subscribing to a hidden resource stays indistinguishable from subscribing to
  one that does not exist. `CompositeHandler` routes `subscribe`/`unsubscribe`
  by URI prefix and `complete` by the reference in its params, and broadcasts
  `set_log_level` and `on_roots_list_changed` to every mount.

### Specification conformance

After the work above, TurboMCP 3.x was audited against the MCP specification
feature by feature — lifecycle, tools, resources, prompts, sampling,
elicitation, roots, completion, logging, progress, cancellation, ping,
pagination, transports, and the `_meta`/security rules — across both wires it
serves, with every finding independently re-checked before being accepted.
Sixteen broken MUSTs came out of it. All sixteen are fixed here.

The three with the widest blast radius:

- **A server refused clients on older spec revisions instead of offering one it
  supports.** `allow_fallback` defaulted to `false`, so a client asking for
  `2024-11-05` or `2025-03-26` — legacy Claude Desktop configs, MCP Inspector
  defaults, older SDK clients — got a hard JSON-RPC error on the *first*
  message and could not connect at all. The lifecycle spec allows exactly two
  outcomes, and refusing is neither: "If the server supports the requested
  protocol version, it MUST respond with the same version. Otherwise, the
  server MUST respond with another protocol version it supports." Deciding
  whether the offer is acceptable is the *client's* call. The fallback
  machinery already existed; it was switched off.

- **The stdio/TCP/Unix reader could silently lose part of a message.**
  `AsyncBufReadExt::read_line` is documented as *not* cancel safe — when it
  loses a `tokio::select!` race, "some data may have been partially read, and
  this data is lost" — and the other arms of that select are fed by
  concurrently spawned handler tasks, so losing the race is routine rather than
  exotic. Any request that did not arrive in a single poll could lose its
  prefix and desynchronise the stream. Reading now happens on its own task,
  which takes it out of the select entirely; the loop awaits `recv()`, which is
  cancel safe.

- **A malformed server-to-client request got no answer at all.** When
  `sampling/createMessage` or `elicitation/create` params failed to
  deserialize, the client propagated the error to a caller that discarded it,
  so nothing was ever sent back. The server stayed blocked on that id — and on
  the line transports `SessionHandle::call` awaits with no timeout, so the hang
  was permanent. Both paths now answer `-32602`.

The rest, briefly:

- `outputSchema` was stripped from every tool for 2025-06-18 clients, but
  `outputSchema` is *in* the 2025-06-18 `Tool` schema — it arrived in that
  revision alongside `structuredContent`. Those clients received structured
  output with nothing to validate it against. Three tests had pinned the
  mistake.
- `URLElicitationRequiredError` carried a flat `{url, description}` where the
  spec requires `data: { elicitations: [...] }` with a **required** array, so a
  conformant client could not read the URL or correlate the completion
  notification. The correct entry type already existed in the crate.
- The client answered `-32601 Method not found` to a server `ping`, making a
  healthy client look dead to the very mechanism that checks liveness.
- The client cancelled its own `initialize` on timeout, which the cancellation
  utility forbids outright — and a slow handshake is exactly when that fires.
- A server emitting `notifications/message` could not declare the `logging`
  capability, because it was gated solely on `#[set_level]`. Logging means "this
  server emits log messages", which every server can do through its context,
  so every server now declares it (see *Release audit*); `#[server(logging)]`
  is still accepted and now has no effect.
- The client advertised `roots.listChanged: true` with no API able to send the
  notification, so a server that cached roots on that promise was never told
  they changed. `Client::notify_roots_list_changed` closes it.
- The client accepted tool-enabled sampling and undeclared elicitation modes it
  had never advertised — the latter handing a URL-mode request to a form
  handler, which sees no schema and typically accepts with empty content, which
  reads to the server as consent.
- HTTP `404` on a session-bearing request was treated as a generic failure
  rather than "this session is gone", so after a server restart the client
  resent the dead id forever instead of re-initializing.
- The Streamable HTTP server never validated `MCP-Protocol-Version` on
  `initialize` or a sessionless `ping` — the two paths that returned before the
  validator ran.
- `turbomcp-proxy` wrapped an already-wrapped `resources/read` result, making
  `contents` an object where the spec types it as an array. Every resource read
  through the proxy was undeserialisable by any typed client.
- The core router ignored the client's requested `protocolVersion` entirely, so
  the WASM/Worker entry points told every client `2025-11-25` regardless of
  what it asked for, then sent it fields that revision alone defines.

### Hardening

The same audit flagged nine behaviours that were conformant but fragile — latent
hangs, silent drops, enforcement that a hostile or merely unusual peer could
trip. All nine are addressed.

- **A panicking handler produced no response at all.** Handler dispatch is
  spawned, and a panic unwound the task before the response was sent, so the
  client waited on an id that would never be answered — and most MCP clients
  have no per-request timeout, which made that wait permanent. All four
  transports now route through a shared helper that converts a panic into
  `-32603`; the connection survives, and the panic is logged in full while the
  client sees only a summary.

- **One malformed capability erased all the others.** Client capabilities were
  deserialized in a single shot with a silent fallback to
  `ClientCapabilities::default()`, so one unparseable sibling — an unknown
  sub-capability, a draft extension, simply a newer peer — made the server
  believe the client had declared *nothing*, and every server-initiated call
  then failed with `capability_not_supported`. Parsed field by field now, which
  is what the spec's "ignore what you do not understand" implies.

- **Auto-pagination truncated lists silently.** All four client loops stopped on
  an empty page even when the server had sent a `nextCursor`. `nextCursor` is
  the only end-of-results signal the spec defines, and an empty page carrying
  one is legal — a server may filter a page down to nothing. They also now stop
  on a repeated cursor rather than burning the page budget. Separately, the
  proxy's four introspection loops were unbounded with no page cap and no
  repeat guard, leaving memory and time under a foreign server's control.

- **The client sent a hardcoded `MCP-Protocol-Version`.** It came from
  compile-time config and was never updated from the handshake, so a client that
  negotiated `2025-06-18` still advertised `2025-11-25` on every subsequent
  request. The negotiated version is now captured from the `initialize`
  response and used thereafter.

- **`ToolResult::with_structured` could write a non-object** into
  `structuredContent` — the one path that skipped the guard every sibling
  applies.

- **Nested composite mount prefixes could shadow a tool.** Names are minted
  `{prefix}_{name}`, so mounting at `x` (exposing `y_z`) alongside `x_y`
  (exposing `z`) produced two entries both named `x_y_z`; routing picks the
  longest prefix, so one tool became permanently unreachable with no error
  anywhere. Mount now rejects nesting and validates the prefix charset.

- **`notifications/roots/list_changed` was classed as an invalid
  client-to-server message** by the direction validator, whose lists were
  sampled rather than complete — and which also listed
  `notifications/tools/updated`, a method MCP does not define. Both directions
  are now enumerated in full.

- **`validate_elicit_result` rejected a conformant URL-mode accept.** Content is
  required on `accept` for *form* mode and omitted for URL mode, where
  `{"action": "accept"}` is the whole correct answer; judged without the request
  there is no way to tell them apart, so that is now a warning, and
  `validate_elicit_result_for_request` applies the rule exactly.

### Optional features and enforcement

Beyond the broken MUSTs and the fragile behaviours, the audit catalogued
optional features that were unimplemented or unreachable. These close the ones
where the gap was visible on the wire.

- **Error codes now follow the specification's assignments.** MCP assigns
  exactly two codes of its own — `-32002` (resource not found) and `-32042` —
  and otherwise names standard JSON-RPC codes for specific conditions. TurboMCP
  used a homegrown `-32001..-32006` scheme that diverged from those names *and*
  reused `-32002` for a failed tool call, so a client keying off the code read a
  tool failure as a missing resource. The mapping is now:

  | Condition | Was | Now | Source |
  |---|---|---|---|
  | Resource not found | `-32004` | `-32002` | `resources.mdx` |
  | Unknown tool | `-32001` | `-32602` | `tools.mdx` |
  | Invalid prompt name | `-32003` | `-32602` | `prompts.mdx` |
  | Capability not supported | `-32006` | `-32601` | `completion.mdx` |
  | Tool ran and failed | `-32002` | `-32603` | — (must vacate `-32002`) |

  `ErrorKind` stays richer than the wire; the code is its lossy projection, and
  a failed tool call still carries the exact kind in `_meta` under
  `io.turbomcp/errorKind`. The retired codes are still understood on *ingress*,
  so a peer running an older TurboMCP is read correctly.

- **Schema-required parameters are enforced.** `tools/call`, `resources/read`
  and `prompts/get` defaulted a missing `name`/`uri` to the empty string and
  then reported "not found" — a different error about a different thing. They
  now answer `-32602` naming the missing member. `completion/complete` validates
  its `ref` and `argument` shape the same way, after first checking the
  capability: a server that does not do completions answers "method not found"
  whatever the params look like, rather than implying the method exists.

- **`logging/setLevel` is validated, stored, and applied.** The level was
  accepted as any string and then discarded — nothing filtered the server's
  output, so a client believed it had quieted a server that was still emitting
  everything. The eight RFC 5424 severities are now enforced (`-32602`
  otherwise), the accepted level is remembered per session, and
  `notifications/message` below it is suppressed. `_meta` also round-trips on
  both the logging and progress notifications, where serde had been dropping it
  irrecoverably.

- **Pagination.** `McpHandler::page_size` and `#[server(page_size = N)]` opt a
  server into paging `tools/list`, `resources/list`,
  `resources/templates/list` and `prompts/list`, minting an opaque `nextCursor`.
  The default stays `None` — returning the whole catalogue is conformant, and
  switching paging on underneath a client that does not follow cursors would
  silently shrink what it can see. Independent of that, a *supplied* cursor is
  now honoured: previously it was ignored entirely, so a client walking pages
  was served page one forever. A malformed cursor, or one minted by a different
  list method, is rejected with `-32602` rather than reinterpreted as an offset
  into the wrong collection.

- **Capabilities stopped over-claiming.** `turbomcp-proxy` mirrored the
  backend's `logging`, `completions` and `resources.subscribe` declarations
  while forwarding none of them, so a client that believed the advertisement got
  "capability not supported" from the proxy. The WASM servers answered
  `logging/setLevel` with a fabricated success while declaring no `logging`
  capability at all; those arms are deleted, so the method now reports itself
  unsupported, which is the truth.

- **Autocomplete respects visibility.** `completion/complete` was the one
  reachability-bearing method `VisibilityLayer` did not gate, so completing
  against a hidden prompt or resource confirmed it existed and leaked its
  argument values. A hidden target is now reported as *not found*, keeping it
  indistinguishable from one that never existed.

### Resources, prompts, roots, elicitation

- **A composite's resource URIs now round-trip.** `list_resources` presented a
  mount's URIs prefixed and `read_resource` stripped the prefix on the way in,
  but results travelling *out* passed through verbatim — so a read echoed the
  mount's own unprefixed URI, and a `resource_link` in a tool result or an
  embedded resource in a prompt message carried a URI matching no mount. A URI
  a client receives is now always one it can hand straight back.

- **`#[resource(mime_type = "…")]` reaches the read.** It was advertised in
  `resources/list` and then dropped: the conversion can only guess from the body
  (`text/plain`, `application/octet-stream`), so the catalogue and the content
  described the same resource differently and a client trusting the listing
  mis-parsed the body. `ResourceResult::with_mime_type` is the seam.

- **The 2025-06-18 downgrade strips `icons` from content blocks.** Only the list
  methods were filtered, but `resource_link` blocks are a flattened `Resource`
  and embedded resources nest one — so the 11-25-only field leaked through every
  tool result, prompt message and resource read.

- **Prompt errors propagate for any error type.** 3.4.0 stopped a prompt
  returning `Err` from rendering as a user message, but only recognised
  `McpResult<T>` and `Result<T, McpError>`. Every other error type still fell to
  the blanket conversion and produced a *successful* prompt whose text read
  "Error: …" — indistinguishable from a real render, and handed to the model to
  act on. Any `Result`-shaped return now propagates, converting the error on the
  way.

- **A client with no roots handler answers `-32601`** rather than an empty
  array. No handler means the `roots` capability was never declared, and "I
  support roots and have none" is a different statement — one that stops a
  server telling the two apart.

- **URL-mode elicitation is properly closed on the client.**
  `notifications/elicitation/complete` was forwarded for any id at all; the
  spec requires ignoring unknown or already-completed ones, since otherwise
  anything able to inject a notification can drive a client's retry logic with
  an id it invented. Ids are now tracked — from URL-mode requests and from the
  `data` of a -32042 error — and consumed on completion.
  `ElicitationResponse::accept_without_content` also expresses the URL-mode
  consent shape, where `content` is omitted by design.

- **The client rejects prompt arguments the schema forbids.**
  `GetPromptRequestParams.arguments` is typed `{ [key: string]: string }`;
  numbers and objects were transmitted and left for the server to refuse.

### Resources, elicitation and flood control

- **`#[resource]` dispatch matches the URI template.** `ResourceTemplate.uriTemplate`
  is specified as RFC 6570, but dispatch took the text before the first `{` as a
  prefix and after the last `}` as a suffix and ignored everything between — so
  `db://{table}/rows/{id}.json` also claimed `db://totally/unrelated/path.json`,
  `db://x.json` and even `db://.json`, and two templates sharing a scheme and an
  extension were indistinguishable, meaning whichever was declared first took
  both. The handler received the raw URI, so it served the wrong resource rather
  than erroring.

  `turbomcp_core::uri_template` now matches against the template's real
  structure. An interior variable is confined to one path segment; a trailing
  variable takes the remainder, so the spec's own `file:///{path}` still means a
  whole path. Concrete resources dispatch before templates regardless of
  declaration order — which of two attributes comes first in a file is not
  something an author should have to reason about. The WASM server calls the
  same helper, so both halves of the SDK route an identical URI identically; its
  old segment-count matcher wrongly refused `{id}.json`.

- **The typed elicitation schema covers every shape the spec allows.** A
  multi-select property failed the *whole* `ElicitationSchema` with `unknown
  variant 'array'`, and a titled single-select parsed but dropped its `oneOf` on
  the way back out. Both are silent from the client's side: the typed accessor
  returns `None`, so a UI renders a free-text box where the server asked for a
  dropdown, or declines outright. `PrimitiveSchemaDefinition` gains `one_of` and
  an `Array` variant, with `add_enum_property` / `add_multi_select_property`
  builders; all four of the spec's examples round-trip byte-identically.

- **Log notifications are rate limited.** Nothing throttled them, so a handler
  logging inside a loop flooded the client with no backpressure — and on the
  line transports the notification queue shares the write side with responses,
  so a log storm delayed the response to the very request producing it. The
  budget is per session; over-budget messages are dropped rather than erroring,
  since `ctx.log()` has to stay effectively infallible, and the count is
  reported on the next admitted message so a client can see the gap. The SSE
  subscriber queue is bounded too — it was unbounded, which is the one place a
  well-behaved server could be made to exhaust its own memory.

  Progress is deliberately *not* throttled: the spec lets the sender pick its
  frequency, and coalescing risks swallowing the final `progress == total`.
  `report_progress` now documents that, with a stride pattern.

- **`ListTasksRequest` carries `_meta`**, and its `limit` is labelled the
  TurboMCP extension it is — the spec has no such parameter and page size is the
  server's decision. The invented server semantics in its docs are gone.

### Capabilities, pagination and metadata

- **The client keeps the server's capabilities, and uses them.** §Operation
  makes "only use capabilities that were successfully negotiated" a MUST on both
  parties, but the client discarded the server's capabilities the moment the
  handshake returned, so `prompts/list` went to any server at all. A strict peer
  answers `-32601` or closes the connection, which reaches the caller as an
  opaque transport failure rather than "this server has no prompts". The
  capabilities are now retained, exposed as `Client::server_capabilities()`, and
  checked before the three prompt entry points put anything on the wire.
  turbomcp-proxy introspection likewise asks each family only if the upstream
  declared it, so fronting a tools-only server yields an empty prompt list
  instead of a failed introspection.

- **The proxy's stdio frontend forwards pagination cursors.** It relayed the
  upstream's `nextCursor` down to its client but dropped that client's `cursor`
  on the way back up, so a client walking pages received page one forever:
  rmcp's `list_all_tools` never terminates against it, and this SDK's own client
  returns a thousand duplicate copies of page one. All four list methods now
  forward the client's params verbatim, which carries `_meta` and
  `progressToken` along with the cursor.

- **Completion responses are held to 100 values.** "Maximum 100 items per
  response" is a property of the wire rather than of any one handler, so it is
  enforced in the router; truncating sets `hasMore`, which is what that flag is
  for.

- **`Client::complete()` is deprecated.** It predates the completion
  specification: `handler_name` went out as a `ref/prompt` name — which must
  identify a prompt from `prompts/list` — and the argument name was hardcoded to
  `"partial"`, which no prompt declares. The best case was `-32602`; the likely
  case was an empty value list that reads as "no suggestions". `complete_prompt`
  and `complete_resource` were always the correct entry points.

- **`#[title("…")]` on a prompt argument.** `PromptArgument.title` was hardcoded
  to `None` with no attribute able to set it, so a client rendering the
  slash-command form the spec illustrates had only the raw Rust identifier to
  label the field — users saw `repo_url` rather than "Repository URL".

- **`Root.uri` states its MUST and can be checked.** The schema says the URI
  must start with `file://`; the doc comment called it "typical" and nothing
  validated it. `validate_root_uri` and `Root::file()` are the checked path, and
  the client warns per offending root when answering `roots/list` rather than
  dropping it — silently removing a root the embedder meant to grant would take
  the server's boundary information away with no signal at all.

### Lifecycle

- **An unsupported negotiated version fails the handshake.** The client parsed
  the server's `protocolVersion` and discarded it — no comparison, no warning,
  no disconnect. Against a server answering `2024-11-05` it proceeded happily
  and then sent 2025-11-25-shaped requests the server could not honour, so the
  mismatch surfaced later as a string of unrelated-looking per-request failures.
  It is now checked before the client marks itself initialized and before
  `notifications/initialized` goes out; an unsupported version disconnects, as
  §Version Negotiation prescribes.

- **`InitializeResult` carries `protocol_version` and `instructions`.**
  `instructions` is the one handshake field written for the model rather than
  the client — the spec says it MAY be added to the system prompt — and it was
  unreachable to applications entirely. turbomcp-proxy now relays both instead
  of hardcoding a compile-time version and `instructions: None`, and
  `ProxyService` overrides `instructions()` so a proxied server's guidance
  survives the hop. `Client::negotiated_protocol_version()` retains the version
  for callers that did not keep the result.

  **Breaking:** `InitializeResult` gained two fields and is now
  `#[non_exhaustive]`, so it can no longer be built by struct literal outside
  the crate. `InitializeResult::new()` and `with_instructions()` replace that;
  marking it `#[non_exhaustive]` in the same release keeps this to one break.

- **Child MCP servers get a chance to shut down.** The stdio shutdown sequence
  sent SIGKILL first and waited afterwards, so every server launched as a child
  died uncatchably: cache flushes, database handles and persisted state in an
  `on_shutdown` hook were silently lost on every disconnect. It now follows what
  §Shutdown > stdio prescribes — close stdin, wait `shutdown_timeout` for a
  voluntary exit, then SIGTERM, then SIGKILL after a new `sigterm_grace`. Drop
  sends SIGTERM rather than SIGKILL for the same reason. `ChildProcessConfig`
  gained `sigterm_grace`; build it with `..Default::default()`.

### Sampling

`sampling/createMessage` is the one request a server assembles itself, so
nothing on the inbound path ever inspects it — not capability negotiation, not
the version adapter. Everything it must satisfy has to be checked where it is
built, and none of it was.

- **`Client::enable_sampling_tools()` and `enable_sampling_context()`.** A
  client's declared sampling capability was hardcoded to `{}` with no API to
  change it, and a spec-abiding server **MUST NOT** send `tools` or `toolChoice`
  to a client that did not declare `sampling.tools`. A TurboMCP client could
  therefore never take part in 2025-11-25 tool-augmented sampling, no matter
  what its handler supported — including against TurboMCP's own server, which
  enforces the rule. `ClientCapabilitiesBuilder::enable_sampling_with` mirrors
  this on the const-generic path so both capability-construction routes agree.

- **Message content constraints are enforced.** `CreateMessageRequest::validate`
  checks the two MUSTs in §Message Content Constraints: a message containing
  tool results must contain **only** tool results, and every tool use must be
  answered before the conversation moves on. `RequestContext::sample` refuses a
  sequence that breaks either, and the client answers `-32602` — the code the
  spec names — rather than forwarding it. Without this the payload reached
  Anthropic, OpenAI or Gemini and came back as an opaque 400, three steps
  removed from the mistake that caused it.

- **11-25-only content cannot reach a 2025-06-18 client.** `McpSession` gains
  `protocol_version()`, implemented by all four transports; a handler can now
  ask which wire it is writing to, which was previously impossible. `sample()`
  refuses multi-block and `tool_use`/`tool_result` content on a 06-18 session
  rather than downgrading it: flattening an array changes what the prompt says,
  and dropping a tool result makes the model answer a question it was never
  given the answer to.

- **Task-augmented sampling is refused up front.** A request carrying `task`
  returns `CreateTaskResult`, which has none of `role`/`content`/`model`, and
  there is no server-initiated `tasks/result` path to collect it with. The
  capability gate nonetheless let it through, so the client accepted and started
  a task, `sample()` failed on a deserialize that could never succeed, and the
  task was orphaned until its TTL expired.

- **`includeContext: "thisServer"/"allServers"` is gated.** Both values are
  soft-deprecated and a server SHOULD NOT use them against a client that did
  not declare `sampling.context`. The refusal applies on 2025-11-25 sessions,
  judged by the negotiated version, so the 06-18 wire, where
  `sampling.context` does not exist and both values are fully legal, is
  untouched. `RequestContext::client_supports_sampling_context` lets a handler
  branch rather than discover this from a refusal.

### Streamable HTTP

The flagship remote transport was the one furthest from the transport
specification, and the three gaps compounded: a POST that could not become a
stream forced every server-initiated message onto a stream the spec reserves for
something else, cancellation had nowhere to land, and the event IDs the server
emitted advertised a resumability that did not exist.

- **A POST can now answer with `text/event-stream`.** §Sending Messages item 5
  permits either form, but only a stream can carry what a handler emits *during*
  a request. Everything a handler produced mid-call — `ctx.sample()`,
  elicitation, progress — was previously pushed onto the standalone GET stream,
  which §Listening for Messages item 4 reserves for messages **unrelated** to a
  running request. A conforming client that only POSTs, which the spec permits
  since the GET is a MAY, got `-32603 No active SSE stream for HTTP session` from
  every sample and silently lost every progress notification.

  The upgrade is lazy: the dispatch is raced against its own outbound traffic, so
  a handler that says nothing back still gets the single JSON object it always
  did. One that speaks gets a stream carrying its messages and then the JSON-RPC
  response, after which the stream terminates.

- **`notifications/cancelled` is honoured over HTTP.** The other three transports
  each kept a registry of in-flight handlers; HTTP had none, so `ctx.is_cancelled()`
  was permanently `false` on the transport where long tool calls are most common.
  A client that abandoned a ten-minute call still paid for it server-side, and the
  202 made the cancel look accepted. The registry is **per session**, which is
  load-bearing: one server multiplexes many clients, and a flat map keyed by
  request id would let anyone cancel anyone else's request by guessing an id.

- **SSE streams are resumable.** `Last-Event-ID` was never read, so a reconnect
  after a network blip got a brand-new empty stream and the client never learned
  it had missed a progress notification or a `list_changed`. Streams are now
  entries that outlive their connections, each with a cursor and a bounded
  history; a GET carrying `Last-Event-ID` re-attaches to the stream that id names
  and replays only what that stream sent after it. Never across streams and never
  across sessions, both of which §Resumability forbids. This works for streams
  opened by a POST as well as by a GET, as the spec requires.

- **A panicking handler is answered rather than dropped.** An unwind used to
  propagate into hyper, which closed the connection with no response at all,
  leaving a client without a per-request timeout waiting forever. Dispatch now
  runs on its own task and a panic becomes `-32603`, matching what the other
  three transports already did. The same change means a client disconnect no
  longer kills the handler mid-flight, which is what §Sending Messages item 6
  asks for: "Disconnection SHOULD NOT be interpreted as the client cancelling its
  request."

### Release audit

Before release, the whole of 3.5.0 was audited again, end to end and crate by
crate, against the 2025-06-18 and 2025-11-25 specifications — including the
work above. It found that several fixes had reached one transport, one
dispatcher or one wrapper and not the others, that two of this release's own
fixes had introduced bugs, and that whole areas — MCP authorization, the WASM
server, the proxy's stdio side — had never been conformant. Everything below
is fixed here.

#### Wire compatibility

- **The client failed the handshake with every TypeScript-SDK server.** It sent
  `"params": null` on parameterless notifications, including
  `notifications/initialized`. JSON-RPC requires `params` to be a structured
  value when present, and the TypeScript SDK's schema rejects `null`: an HTTP
  server answered 400, and a stdio server silently dropped the notification, so
  its `oninitialized` never ran. `params` is now omitted.
- **A `#[tool]` could not return `-32042`.** The macro folded every `McpError`
  into an `isError` result, so the one error the spec defines as a JSON-RPC
  error for the client to act on never reached it. It now propagates, and its
  `data.elicitations` entries carry the required `"mode": "url"`.
- **URL-mode elicitation could not work end to end.** There was no way to
  declare `elicitation.url` (now `Client::enable_elicitation_url()`), no public
  way to register the completion handler (now `set_elicitation_complete_handler`),
  and the client dropped a JSON-RPC error's `data` — for -32042, the URLs.
  Incoming requests are also checked against the capabilities the client
  actually sent, not against what its handlers imply.
- **The routing enums were not the wire shape.** `ClientRequest`,
  `ServerRequest`, `ClientNotification` and `ServerNotification` put a
  variant's params beside `method` rather than under `params`; they are
  deprecated.

#### Streamable HTTP

- **The TurboMCP client and server broke each other.** The client kept one
  `Last-Event-ID` for every stream and sent it on POSTs, so its GET reconnect
  re-attached to a finished POST stream and the standalone channel was lost for
  good. The GET also sent the configured rather than the negotiated protocol
  version, which the server answers 400 on a downgraded session. Each stream now
  keeps its own cursor, and POST, GET and DELETE share one header builder — the
  DELETE had been sent with no credentials, version or custom headers at all.
- **Every SSE stream was cut at 30 seconds.** The client's request timeout was
  reqwest's whole-request timeout, which runs until the body ends; a slow tool
  call's result was lost and the call hung. Streams are now bounded per chunk,
  a cut POST stream is resumed from its own last event id, and the SSE `retry`
  field — a MUST in 2025-11-25 — is honoured.
- **A result finished after the client dropped was lost**, and the resuming
  GET hung, because the response was only ever written by the dropped body.
  It is now kept, replayed on resume, and the stream then ends. Stream
  eviction no longer takes the listening GET stream or an unanswered POST.
- **Sessions never expired** and had no cap; idle sessions are now reaped
  (default one hour) and `initialize` past `max_http_sessions` gets 503.
- **After a 404 the client re-initializes.** The transport reports
  `TransportError::SessionExpired`, and `Client` re-runs the handshake once
  with its original `initialize` request and retries the call.
- `trusted_proxies` never took effect (proxy headers were matched
  case-sensitively); `allow_missing_origin` admits non-browser clients without
  weakening the Origin check; opt-in CORS; a cross-origin SSE `endpoint` event
  is refused rather than followed with the bearer token.

#### MCP authorization

The native server had none. `turbomcp-auth` shipped the pieces and no
transport called them.

- **`ServerConfig::authorization(HttpAuthorization)`** makes the Streamable
  HTTP server an OAuth 2.1 protected resource: RFC 9728 metadata at
  `/.well-known/oauth-protected-resource` (path-inserted and root), `401` with a
  `WWW-Authenticate` challenge carrying `resource_metadata` and the supported
  scopes, `403 insufficient_scope`, tokens from the header only, the principal
  on the request context, and each session bound to the principal that created
  it. `turbomcp_auth::server::JwtBearerValidator` validates JWTs for it,
  including the audience check the spec requires.
- **The HTTP client answers challenges.** `StreamableHttpClientConfig::auth_provider`
  is handed the parsed `AuthChallenge` on a 401/403 and the request is retried
  once; `turbomcp_auth::discovery::ClientDiscovery` goes from the challenge to
  the authorization server's endpoints in the 2025-11-25 discovery order, and
  refuses a server that does not advertise S256 PKCE.
- **Security fixes in `turbomcp-auth` and `turbomcp-dpop`:** `OAuth2Provider`
  now validates token audience (it accepted any token its userinfo endpoint
  did); the RFC 8707 `resource` parameter is sent on authorization, token and
  refresh requests; `nbf` is enforced; SSRF checks are pinned to the
  connection, cover the JWKS URI, and no longer let IPv4-mapped IPv6 addresses
  through; JWKS fetches follow no redirects and coalesce; redirect URIs must be
  HTTPS or loopback unless custom schemes are opted into; Protected Resource
  Metadata carries `authorization_servers` as an array. `DpopValidator` is
  removed: it verified neither the proof's signature nor its HTTP binding.

#### Connection transports

The stdio/TCP/Unix, WebSocket and channel transports now share one session
implementation, so these land in all of them:

- **Abandoned server requests leaked their slot** — a regression from this
  release's own 60-second timeout. After 64 unanswered samples or elicitations
  a connection could never make another. Slots are reclaimed, and the client is
  sent `notifications/cancelled` for requests the server stops waiting on.
- **A disconnect could hang the server.** A handler emitting progress after the
  client left blocked forever on an undrained queue, so `on_shutdown` never ran
  on stdio and TCP/Unix connection slots were never released.
- **Any TCP or Unix peer could exhaust memory** by never sending a newline;
  lines are now bounded as they arrive, honouring `max_message_size`, which was
  ignored. The client transports (stdio, TCP, Unix, child process) are bounded
  too and survive an oversized line instead of dying.
- **`logging/setLevel` and log rate limiting did nothing outside HTTP**, since
  only HTTP had a session id to key them by. Every connection has one now.
- **The client reordered notifications** — progress could arrive out of order
  and after the call returned — and ignored a server's cancellation of the
  requests it had sent. Notifications are delivered in order, and a cancelled
  sampling/elicitation/roots handler is aborted without answering.

#### Server features

- **Wrappers advertised what they did not serve.** `MiddlewareStack` forwarded
  capabilities but not `complete`, `set_log_level`, `subscribe`, the tasks
  methods, `instructions` or `page_size`, so each answered "not supported".
  All are forwarded; `CompositeHandler` stops advertising `tasks` it cannot
  route.
- **Per-session visibility now applies to listings.** It gated calls but not
  `tools/list`, so after `enable_for_session` a client re-listed and saw
  nothing new. `McpHandler::list_tools_for` and friends pass the caller's
  context.
- **Every server declares `logging`**, which the spec requires of any server
  that emits log messages, and `ctx.log()` is available to every handler.
- A mounted server's `notifications/resources/updated` carries the composite
  URI; external links in its content are left alone. URI template variables
  are percent-decoded before the traversal check, so RFC 6570-expanded URIs
  route. `execution.taskSupport` is enforced on servers declaring task
  augmentation. Progress that does not increase is not sent. Non-string
  cursors are -32602; resource-not-found carries `data.uri`.
- **Form elicitation is checked both ways**: the schema must be a flat object
  of primitives (and 2025-06-18-representable on that wire), and accepted
  content must match it. `modelPreferences` priorities must lie in `0..=1`.
- `ProtocolConfig::strict` offers its one version instead of refusing a
  client, and `initialize` no longer refuses schema-valid `clientInfo`.
- Macros: raw identifiers, and parameters named `args` or `ctx`, no longer
  break `#[server]`; unknown attribute keys are errors; unknown tool arguments
  are refused as the advertised schema says; new `#[resource(audience, priority,
  last_modified, size)]` and `#[tool(task_support)]`.

#### WASM

`turbomcp-wasm` had six JSON-RPC dispatchers, and most of this release's fixes
had reached one of them. Every entry point now goes through the core router and
the 2025-06-18 adapter, which fixes notifications (202, never a response),
version negotiation, `ping`, error codes, pagination and template matching in
one place. Also: auth, JWKS and crypto work on Cloudflare Workers (they called
`window()`, which Workers lack); Durable Object stores no longer fail every
write; tool schemas keep `$defs`; `#[resource("x://{var}")]` registers a
template; Streamable HTTP validates `MCP-Protocol-Version`, requires sessions,
and bounds its store; Origin is validated by default; the principal reaches
handlers; and the browser and WASI clients speak Streamable HTTP.

#### Proxy, CLI and companion crates

- **`turbomcp-proxy`'s stdio frontends are rebuilt on `ProxyService`**, so
  they complete a real handshake (they answered `initialize` with bare
  capabilities, or not at all), no longer write logs to stdout or answer
  notifications, and work with every backend. Upstream errors pass through
  unchanged, icons and `_meta` survive, `generate` produces crates that compile,
  the REST adapter starts, and SSRF checks cover every spelling of an internal
  address. `--jwt-secret` now requires `--jwt-audience`.
- **`turbomcp-cli`** reaches HTTP servers by default at the URL given (it
  posted to `/mcp/mcp`), and its `full` template logs to stderr.
- **`turbomcp-openapi`** encodes path parameters (a value could rewrite the
  host and take the operation's credentials with it), re-validates redirects
  for SSRF, returns `structuredContent` for the `outputSchema` it declares,
  emits valid 2020-12 schemas, and exposes templated GETs as resource
  templates.
- **`turbomcp-grpc`** negotiates the protocol version and carries tool hints,
  output schemas and structured content; **`turbomcp-telemetry`** actually
  records duration and status on spans and stops exporting resource URIs by
  default.

#### Documentation

Every code sample in the READMEs and the documentation site now compiles
against 3.5 and describes current behaviour. Many showed APIs that never
existed — an `McpServer` builder, injected logger and cache parameters,
`#[validate]`, `McpError` enum variants — or handler signatures the macros
reject.

### Changed

- **`RichContextExt::report_progress` and `report_progress_with_token` are
  removed**, superseded by the inherent `RequestContext::report_progress`. This
  is a breaking change to `turbomcp-protocol`'s public API, and it is deliberate:
  the removed methods could not be fixed in place. An inherent method takes
  precedence over a trait method of the same name, so any call site would have
  bound to the new one regardless — and the old behaviour was itself the bug.
  `report_progress_with_token` has no replacement by design, because choosing
  your own token is precisely what the specification forbids.

  Callers move from `ctx.report_progress(50.0, 100.0, Some("…"))` to
  `ctx.report_progress(50.0, Some(100.0), Some("…"))`, and their notifications
  start carrying the client's token instead of a fabricated one. Note that the
  trait was never re-exported from the `turbomcp` facade — it was reachable only
  through `__macro_support`, a `#[doc(hidden)]` module documented as not part of
  the public API — so for anyone depending on `turbomcp` alone, progress
  reporting was unreachable in the first place.

- **`turbomcp-wasm`'s `RichContextExt::report_progress` is renamed
  `log_progress`.** It formats a percentage to the console and never touched the
  wire, so it was not progress reporting in the MCP sense; it now says so, and
  the name is free for the method that is.

- **`Root` and `ListRootsResult` moved to `turbomcp-types`** so that
  `RequestContext::list_roots` can return them without `turbomcp-core` depending
  on `turbomcp-protocol`. Both are re-exported from `turbomcp_protocol::types`,
  with their fields unchanged, so existing paths keep resolving.

- **The release audit's breaking changes** — removed unsafe or wrong APIs,
  fields added for authorization and session policy, the WASM and proxy
  rebuilds — are listed with upgrade steps in `MIGRATION.md`.

- **`#[server]` now generates `server_capabilities()`** rather than relying on
  the trait default. For a macro server the result is identical for tools,
  resources, and prompts — the lists are static — and it is what lets the four
  new markers advertise themselves.

### What `cargo semver-checks` says

Thirteen of the twenty-three checked crates fail against the 3.4.0 baseline;
ten are clean (`turbomcp`, `-core`, `-cli`, `-stdio`, `-tcp`, `-unix`,
`-websocket`, `-wire`, `-transport-traits`, `-transport-streamable`). Almost every
failure is one of three things: a public field added to a struct that could be
built by literal, a type or function removed because it was wrong, or a
feature removed because it gated nothing. Upgrade notes for each are in
`MIGRATION.md`.

| Crate | What breaks | Why |
|---|---|---|
| `turbomcp-auth` | duplicate DCR types and `validate_canonical_resource_uri` removed; `ProtectedResourceMetadata.authorization_servers` (RFC 9728 array); `OAuth2Config.allow_custom_scheme_redirect`; `FetcherError::AllEndpointsFailed` fields | wrong wire shape, dead duplicates, and the redirect-URI MUST |
| `turbomcp-dpop` | `DpopValidator`, `ValidatedDpopClaims` removed | it verified neither signature nor HTTP binding |
| `turbomcp-client` | `InitializeResult` `#[non_exhaustive]`; `HandlerRegistry.elicitation_complete` | handshake fields; the completion handler had nowhere to live |
| `turbomcp-http` | `StreamableHttpClientConfig.auth_provider`; the config is no longer `UnwindSafe` | answering authorization challenges |
| `turbomcp-server` | `ServerConfig.http_sessions` / `.authorization`, `OriginValidationConfig` fields | session expiry, MCP authorization, missing-Origin policy |
| `turbomcp-transport` | `ChildProcessConfig.sigterm_grace`, `OriginConfig.allow_missing` | graceful child shutdown; missing-Origin policy |
| `turbomcp-types` | `PrimitiveSchemaDefinition::Array` and `one_of`; `EnumSchema::LegacyTitledSingleSelect`; `URLElicitationRequiredError` reshaped | elicitation schemas the spec permits; the -32042 shape the spec requires |
| `turbomcp-protocol` | `RichContextExt::report_progress*` removed; `_meta` on three types | the removed methods were the progress-token violation; the fields are wire fields |
| `turbomcp-wasm` | handler type parameters, `WithAuth::principal`, `StreamableExt`/`AuthExt` now blanket over `McpHandler`; browser client no longer `Send` | the consolidation onto the core router |
| `turbomcp-proxy` | introspection types replaced by protocol types; `proxy::backends` removed; codegen context fields; dead `reqwest`/`tokio-tungstenite` features | lossless relay; the stdio rebuild |
| `turbomcp-openapi` | `ExtractedOperation.request_body_required` | `body` was marked required when it was not |
| `turbomcp-grpc` | proto structs gained fields; `health`/`reflection` features removed | carrying hints, schemas and `_meta`; the features gated nothing |
| `turbomcp-telemetry` | `tracing-json`/`tracing-pretty` features removed | they gated nothing |

`turbomcp-protocol`'s report also lists `types::Root` and `ListRootsResult` as
removed. They are not: they moved to `turbomcp-types` and are re-exported at
the same paths, and the checker does not follow re-exports across crates.

`turbomcp-core` stays clean despite carrying much of this release: new
behaviour went into defaulted trait methods and existing maps rather than new
struct fields, deliberately.

## [3.4.0] - 2026-09-14

A downstream team filed seven gaps in the handler contract — places where what a
handler returned was not what reached the client. All seven are fixed. Every one
had the same shape: information the handler held, that the SDK discarded before
the wire.

- A tool's error **kind** was flattened to display text, so a client could not
  tell bad input from an internal fault, and `McpError` had nowhere to carry
  structured detail onto a JSON-RPC error's `data`.
- `Json<T>`, the wrapper whose entire purpose is typed output, never populated
  `structuredContent` — and the code that did populate it wrote values there
  that the schema forbids.
- The server-level `instructions` string had **no outlet at all**: the field was
  defined in the schema and on `InitializeResult`, and no code path emitted it.
- A `#[prompt]` returning `Err` had it rendered as a *user message* reading
  `Error: …`, so a failed render was indistinguishable from a successful one.
- `#[server]` metadata was literal-only, and the content types needed to build a
  result by hand were not re-exported.
- Handler bodies were inlined into the dispatch state machines, making every
  `tools/call` future as large as the fattest tool in the server.

**Why this is 3.4.0 and not 4.0.** The 3.x line exists to keep existing servers
working, and 4.x is where breaking work belongs — so the bar here is that
upgrading should be uneventful. Nearly everything below is additive or a
spec-compliance correction. Two changes need a moment's attention: a new field on
`ErrorContext` that `cargo semver-checks` flags but that no realistic caller
touches (*A note on `ErrorContext`*), and three behaviour corrections where the
old behaviour was itself the bug (*Fixed*). Read those two sections and you have
read the upgrade.

### Added

- **Tool errors keep their kind.** A `#[tool]` returning `Err(McpError)` still
  reports a tool execution error (`isError: true`, per SEP-1303, so the model
  can self-correct), but the classification the convention used to discard now
  travels in `_meta`: `io.turbomcp/errorKind` (the `ErrorKind`, snake_case) and
  `io.turbomcp/errorCode` (its JSON-RPC code). A client can finally tell bad
  input from an internal fault. The spec reserves `_meta` for exactly this —
  data the client application consumes rather than the model. Applies to
  argument-validation failures too. Available to hand-written handlers as
  `McpError::to_tool_result`, and the key names as `turbomcp_core::meta_keys`.

- **`McpError::with_data`** attaches a `serde_json::Value` that reaches the
  client: as the JSON-RPC error object's `data` member, which was hard-coded to
  `None`, and as `io.turbomcp/errorData` in a tool result's `_meta`. Nothing
  else in the error is forwarded — `operation`, `component`, and
  `source_location` stay server-side — so this is the one place to put
  machine-readable detail: a field path, a retry hint, a validation report.
  See *A note on `ErrorContext`* below.

- **`#[server(instructions = "...")]`** fills the `initialize` result's
  `instructions` field, which had no outlet: the string was defined in the MCP
  schema and by `InitializeResult`, but no code path ever emitted it. Backed by
  a new `McpHandler::instructions` method that defaults to `None`, so the field
  stays off the wire unless a server supplies one. `CompositeHandler` gains
  `with_instructions`; a mount's own instructions are deliberately not merged,
  since each was written for a standalone server and would contradict the
  composite's prefixed tool names.

- **`#[server]` accepts `title`, `website_url`, and `icons`**, and every value
  is now an expression rather than a string literal, so server identity can come
  from the build or the environment:
  `#[server(name = "svc", version = env!("CARGO_PKG_VERSION"))]`.

- **Content types re-exported from `turbomcp`** — `Content`, `TextContent`,
  `ImageContent`, `AudioContent`, `EmbeddedResource`, `TextResourceContents`,
  `BlobResourceContents`, `ResourceTemplate`, `Annotations`,
  `ToolAnnotations`, `ToolOutputSchema`, `Icon`, and `MetaMap`. Assembling a
  result by hand previously meant depending on `turbomcp-types` directly or
  reaching through `ResourceContents::Text`.

### Fixed

- **`Json<T>` now emits `structuredContent`.** It only ever produced a text
  block, so the one wrapper whose entire purpose is typed output was the one
  that never populated the typed field, and callers built `ToolResult` by hand
  to get it. The value is placed in `structuredContent` **when it serializes to
  a JSON object**, and always mirrored into a text block for clients that
  ignore structured output.

- **`structuredContent` can no longer hold a non-object.** Every MCP schema
  version this SDK speaks types the field as `{ [key: string]: unknown }`, but
  `ToolResult::json` wrote any JSON value there — so returning a `Vec<T>` or a
  `serde_json::Value` array from a tool produced a result that strict clients
  reject outright, the same failure mode as the 3.3.0 `$defs` bug. Arrays and
  scalars now travel in the text block only. **Behaviour change:**
  `ToolResult::json(&vec![…]).structured_content` is now `None`; use an object
  wrapper if a client depends on that field.

- **`#[prompt]` handlers propagate `McpError`.** An `Err` was rendered as a
  *user message* reading `Error: …`, so a failed render was indistinguishable
  from a successful one and the model was asked to act on the failure — despite
  the trait comment promising propagation. A prompt returning `McpResult<T>` or
  `Result<T, McpError>` now returns a JSON-RPC error. Handlers with other error
  types keep the old rendering, which is all a bare `Display` value allows.

- **Handler bodies no longer inflate the dispatch futures.** `call_tool`,
  `read_resource`, and `get_prompt` are each generated as one `async` block
  with a `match` arm per handler, so the resulting state machine was at least as
  large as the fattest handler body — and it is returned by value, moved into
  tasks, and held for the whole call. A 30-tool server whose largest tool held a
  10 KiB local measured a 10776-byte `call_tool` future; boxing each arm brought
  it to 192 bytes, and the size is now independent of handler count and body
  size alike. One allocation per dispatch, against JSON parsing already on that
  path.

  (The original report attributed this to arms *summing* into one frame. They do
  not — `rustc` overlaps disjoint match arms, so the cost was max-over-arms, not
  the sum. Boxing removes it either way.)

- **Unknown `#[server]` attribute keys are a compile error** instead of being
  silently dropped, matching what `#[tool]` has done since 3.2.0. This only
  affects code carrying a key that never did anything, such as a typo.

### A note on `ErrorContext`

Storing the `with_data` payload required a new public field on
`turbomcp_core::error::ErrorContext`, and `cargo semver-checks` classes that as
a major break (`constructible_struct_adds_field`): code that builds the struct
with an exhaustive literal —
`ErrorContext { operation, component, request_id }` — stops compiling.

We are shipping it in a minor anyway, deliberately. `ErrorContext` is a context
bag that exists to be defaulted and then filled through
`McpError::with_operation`, `with_component`, and `with_request_id`; those
builders have always been the documented and only sensible way to reach it.
Nothing constructs it literally in this repository, and a downstream doing so
would be reaching past the API into a struct that carries no invariants. The
fix, if anyone is: add `..Default::default()`.

The alternative was to leave the gap open until 4.x, and that traded a
real, reported defect — a server having no way to tell a client *why* a call
failed — against a break with no plausible victim. Every other change in this
release is additive; the workspace is otherwise clean against the 3.3.0
baseline.

### Internal

- **22 unused `[workspace.dependencies]` entries dropped** — 16 were referenced
  by no crate at all (`jsonschema`, `testcontainers`, `insta`, `quickcheck`,
  `quickcheck_macros`, `mock_instant`, `doc-comment`, `color-eyre`, `flume`,
  `tracing-appender`, `clap_complete`, `time`, `hyper`, `hyper-util`,
  `walkdir`, `crossbeam-channel`); the other six (`ciborium`, `tokio-stream`,
  `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp`,
  `metrics-exporter-prometheus`) had one consumer that already declares the
  dependency directly with its own feature set, so the workspace copy
  described features nobody built with. `Cargo.lock` is unchanged and no
  published manifest moved. The `rand`/`sha2` comments in the same table
  still read "pinned to 0.9" / "pinned to 0.10" after 3.3.0 moved them to
  0.10 / 0.11; they now say which third parties keep the older generation in
  the lockfile.
- **Async mmap tests no longer assert wall-clock bounds** —
  `test_mmap_message_from_file_async_performance` and
  `test_mmap_batch_from_jsonl_file_async_concurrency` in `turbomcp-protocol`
  required each `from_file_async` / `from_jsonl_file_async` call to finish in
  under 100 / 150 ms, which flaked under CI load during the 3.3.0 sweep and
  proved nothing about the property they were written for. Both are replaced
  by `*_does_not_block_runtime` tests that run the call on a `current_thread`
  runtime whose single blocking thread is held until a canary task has been
  polled: the call can only complete after yielding to the scheduler, so an
  implementation that did the I/O inline fails deterministically and machine
  load can't change the verdict.

## [3.3.0] - 2026-09-09

One fix: `#[tool]` schemas for parameters with nested types were not valid
JSON Schema documents, and strict clients rejected every tool on the server
because of it. Plus a full dependency refresh: six open advisories and one
yanked crate cleared from the lockfile, and every direct dependency moved to
its current major.

**This is a minor, not a patch, release.** Three of the upgraded majors
(`jsonwebtoken` 11, `tokio-tungstenite` 0.30, `tower-http` 0.7) appear in
public signatures of `turbomcp-auth`, `turbomcp-dpop`, `turbomcp-proxy`, and
`turbomcp-websocket`, so a crate that passes those libraries' types into
TurboMCP has to move to the same major. Each is called out under *Changed*
with the one-line fix. `cargo semver-checks` reports nothing in TurboMCP's own
surface, and nothing else in the 3.x API moved.

### Security

- **Six RUSTSEC advisories cleared from `Cargo.lock`** — `h2` 0.4.14 → 0.4.19
  (RUSTSEC-2026-0258, unbounded empty DATA frames; reachable on every HTTP/2
  path through `hyper`, `axum`, `reqwest`, and `tonic`), `rkyv` 0.8.16 → 0.8.18
  (RUSTSEC-2026-0233/0234/0235, archive validation; reached from
  `turbomcp-core`), `crossbeam-epoch` 0.9.18 → 0.9.21 (RUSTSEC-2026-0204), and
  `quinn-proto` 0.11.14 → 0.11.17 (RUSTSEC-2026-0185; in the lockfile through
  `reqwest`'s optional HTTP/3 support, which no TurboMCP feature enables). The
  four unsound warnings (`anyhow`, `event-listener`, `memmap2`, `scc`) resolve
  with the same refresh; `cargo audit` and `cargo deny check` are both clean.

### Changed

- **`jsonwebtoken` 10 → 11 in public signatures** —
  `JwtValidationResult::algorithm` and `JwtValidator::with_algorithms`
  (`turbomcp-auth`), the `helpers` module of `turbomcp-dpop`
  (`algorithm_to_jwt`, `jwt_to_algorithm`, `private_key_to_encoding_key`,
  `public_key_to_jwk`, `jwk_to_decoding_key`), and
  `ProxyAuthConfig::with_algorithm` (`turbomcp-proxy`) take or return
  `jsonwebtoken` types. *Breaking if your crate also depends on
  `jsonwebtoken`* — bump it to `11`, otherwise the two `Algorithm`s are
  different types and won't unify.
- **`tokio-tungstenite` 0.29 → 0.30 in public signatures** —
  `WebSocketBidirectionalTransport::send_raw_message` (`turbomcp-websocket`)
  takes a `tungstenite::Message`. *Breaking if your crate also depends on
  `tokio-tungstenite`* — bump it to `0.30`.
- **`tower-http` 0.6 → 0.7 in public signatures** —
  `turbomcp_proxy::runtime::build_cors_layer` returns a
  `tower_http::cors::CorsLayer`. *Breaking if you compose that layer into your
  own `tower-http` stack* — bump it to `0.7`.
- **Every other direct dependency is on its current major** —
  `opentelemetry`/`opentelemetry_sdk`/`opentelemetry-otlp` 0.31 → 0.32 with
  `tracing-opentelemetry` 0.32 → 0.33 (no OpenTelemetry type is in a public
  signature; `turbomcp-telemetry` exposes only `tracing` types), `syn` 2 → 3, `p256` 0.13 → 0.14, `simd-json`
  0.17 → 0.18, `brotli` 8 → 9, `lz4_flex` 0.13 → 0.14, `base64` 0.22 → 0.23,
  `sha2` 0.10 → 0.11, `rand` 0.9 → 0.10, `compact_str` 0.9 → 0.10,
  `convert_case` 0.11 → 0.12, `comfy-table` 7 → 8, `dirs` 6 → 7, `wit-bindgen`
  0.57 → 0.61. Three crates needed source changes — `turbomcp-macros` for
  `syn` 3's `FnModifiers`, `turbomcp-dpop` for `p256` 0.14's `Generate` and
  SEC1 APIs, `turbomcp-cli` for `comfy-table` 8's `TableStyle` — and the rest
  compiled as-is. Where an older major is still in `Cargo.lock` it arrives
  through a third party (`axum` 0.8 pins `tokio-tungstenite` 0.29, `reqwest`
  pins `tower-http` 0.6, `yubihsm` pins `p256` 0.13) and can't be selected
  from this side.
- **Compatible dependencies refreshed too** — notably `metrics` 0.24.5 →
  0.24.6 (0.24.5 was yanked), `redis` 1.2 → 1.7, `hyper` 1.9 → 1.11, `tokio`
  1.52 → 1.53, `reqwest` 0.13.3 → 0.13.5, `uuid` 1.23 → 1.26, `time` 0.3.47 →
  0.3.55, and `wasm-bindgen`/`js-sys`/`web-sys` to 0.2.128/0.3.105. MSRV stays
  1.89.0.

### Fixed

- **`#[tool]` input schemas no longer carry dangling `$ref`s** — any parameter
  whose type needs a JSON Schema definition (`Vec<T>`, `Option<Vec<T>>`, a
  struct with a struct field) produced `"$ref": "#/$defs/T"` next to a `$defs`
  block nested *inside the property*, where a root-relative pointer cannot find
  it. The macro ran `schema_for!` once per parameter and inserted each *root*
  schema under `properties.<name>` whole, so every property also declared its
  own `$schema` and a `title` holding the Rust type name. Validating clients
  reject the whole request over one such tool: llama.cpp's `llama-server`
  answers HTTP 400 with `Error resolving ref #/$defs/T: $defs not in {...}`,
  taking the server's entire catalog offline for that host; non-validating
  hosts lose grammar-constrained argument generation for the tool. All
  parameters are now rendered through one shared `SchemaGenerator`, so a tool
  schema is a single document: properties keep the parameter type inlined as
  before, definitions land in one root `$defs`, `$schema`/`title` leave the
  properties, two parameter types that share a name get distinct definitions
  instead of one overwriting the other, and a self-referential type points at
  `#/$defs/T` rather than `"$ref": "#"` (which resolved to the tool schema, not
  the type). Reported with a repro in Epistates/turbovault#51; 4.x builds one
  args struct per tool and was never affected.

## [3.2.0] - 2026-08-27

Streamable HTTP correctness — a client response hang, CRLF SSE parsing,
POST-stream primer events, a reconnect storm — plus transport hot-path
performance and an interoperability fix for clients that recycle request ids.

Most of this release was contributed by @ForrestThump (#14, #15, #16, #18,
#19, #20, #21, #24) — thank you!

**This is a minor, not a patch, release.** Two changes below alter the public
API in ways a strict semver check calls breaking; both are called out under
*Changed* with the one-line fix. Nothing else in the 3.x surface moved.

### Fixed

- **A client that reuses JSON-RPC request ids is no longer locked out** — every
  transport kept a per-session set of every id it had ever seen and answered a
  repeat with `-32600 "Request ID already used in this session"`. The rule is
  real but it binds the other party: the spec's "MUST NOT have been previously
  used" constrains the *requestor*, whose purpose is correlating a response with
  its request, while a receiver's only obligation is to echo the id back. So the
  check bought the server nothing and made interop depend on a client's
  id-allocation strategy; SEP-2567 re-scopes the constraint to ids that are
  concurrently outstanding, and neither `rmcp` nor TurboMCP v4 enforces it. The
  set was also unbounded, growing for the life of the session. Concurrent reuse
  is still logged as a warning — two responses carrying one id are unmatchable —
  but never refused. (#25)
- **The SSE reconnect loop no longer hammers a server that closes idle
  streams** — backoff was keyed on whether the GET was *accepted*, so a server
  that accepted and then closed the stream was retried with zero delay
  indefinitely (measured: 7,657 connections in 2s). Backoff is now keyed on how
  long the stream actually stayed up. Separately, a routine reconnect was logged
  at `error`/`warn`; a server closing an idle stream is behaving correctly and
  the client reconnecting is it doing its job, so that is now `debug`. Measured
  on the reporter's deployment: 61 SSE error/warn lines in a 90-second window
  before, 0 after. (#24)

- **Streamable HTTP client no longer hangs waiting for POST-response SSE
  streams to close** — `send()` used to block until the server ended the
  request's SSE stream, stalling clients against servers that keep the
  stream open after answering. The client now returns as soon as the
  correlated response (matching request ID with a `result` or `error`)
  arrives; remaining stream messages are still consumed and queued. (#21)
- **SSE event parsing accepts CRLF and lone-CR line endings** — the client
  HTTP transport now normalizes `\r\n` and `\r` to `\n` per the SSE
  specification before splitting events, fixing interop with servers (and
  proxies) that emit CRLF-framed streams. (#21)
- **Spec-required primer event restored on POST-response SSE streams** —
  POST-initiated streams once again open with an empty-data event carrying a
  globally unique, stream-encoding event ID (`{session}-{stream}-0`), giving
  clients a `Last-Event-ID` for resumption as the 2025-11-25 Streamable HTTP
  transport spec recommends. (#16, #17)
- **`McpHandler` public-method types are re-exported** so downstream code can
  name them without depending on internal crates. (#15)
- **`just test` works on Windows.** (#14)

### Changed

- **`StreamableHttpClientConfig` gained `sse_healthy_stream_threshold`**
  (default 10s), which decides whether a closed SSE stream counts as a failure
  worth backing off from. Keep it comfortably under your server's idle timeout.
  *Breaking for exhaustive struct literals* — if you construct this config by
  naming every field, add `..Default::default()`. (#24)
- **`turbomcp_server::transport::http::SessionManager` is no longer public**
  unless the non-public `internal-bench` feature is on. It was internal
  plumbing that had been exposed unintentionally; it is now `pub(crate)` except
  where the benchmarks need it. *Breaking if you named this type* — there is no
  supported replacement, as it was never meant to be part of the API. (#20)
- **Transport per-message overhead reduced** (#20, criterion-verified):
  HTTP client transport metrics moved from `RwLock` to the same lock-free
  `AtomicMetrics` the stdio transport uses; server SSE broadcast payloads are
  shared as `Arc<str>` instead of cloned `String`s per subscriber; SSE frames
  are encoded with a single exact-size allocation; the stdio transport slices
  trimmed lines zero-copy from the read buffer. Benchmarks ship behind the
  new non-public `internal-bench` feature.
- **Duplicate dependency versions consolidated across the workspace.** (#19)
- **Documentation ASCII diagrams realigned.** (#18)

## [3.1.5] - 2026-05-11

Patch release: Streamable HTTP interoperability hardening for RMCP/Codex
clients, plus dogfood coverage for two-way Rust SDK compatibility.

### Added

- **AI-friendly server visibility policy** — `VisibilityLayer` now supports
  exact allowed/disabled/hidden rules for tools, resources, resource templates,
  and prompts, plus a strict read-only tool profile. Consumers can load a
  `VisibilityConfig` from application config to reduce `tools/list` context
  load, keep niche tools callable but unlisted, and block disabled calls,
  including unlisted dynamic calls, as not found.
- **Registry-backed visibility dispatch** — visibility authorization now uses a
  cached component registry populated by list responses or lazily on first
  direct use, with explicit refresh/clear hooks for dynamic servers whose
  advertised components change at runtime.
- **TurboMCP <-> RMCP Streamable HTTP dogfood interop checks** — the dogfood
  benchmark suite now validates RMCP client to TurboMCP HTTP server and TurboMCP
  client to RMCP HTTP server flows, including initialization, tools, resources,
  prompts, and Codex-compatible standalone SSE startup framing.
- **RMCP comparison diligence notes** — added a focused comparison of
  TurboMCP against the official Rust MCP SDK covering implementation strengths,
  feature gaps, compliance risks, and SOTA follow-ups.

### Changed

- **Visibility config APIs now use explicit replacement semantics** —
  `VisibilityConfig` and `VisibilityLayer` expose `with_allowed_*`,
  `with_disabled_*`, and `with_hidden_*` builders for exact-name policy.
  Disabled components are rejected on direct use, hidden components are omitted
  from list responses but remain directly usable, and disabled rules win over
  hidden or allowed rules.
- **HTTP clients open SSE only after session establishment** — Streamable HTTP
  clients now defer the GET SSE connection until the server has issued an
  `Mcp-Session-Id`, matching RMCP server expectations for session-scoped
  streams.
- **Release-facing metadata now targets 3.1.5** — workspace manifests, internal
  crate dependency pins, lockfile entries, and Cargo-facing demo snippets
  identify the patch release consistently.

### Fixed

- **Standalone Streamable HTTP SSE startup no longer emits an empty data
  event** — TurboMCP server now opens GET streams with an SSE comment and
  reserves `data:` events for real JSON-RPC messages, avoiding rmcp/Codex
  startup failures on clients that parse empty primers as payloads.
- **POST SSE primer events no longer break the TurboMCP HTTP client** — empty or
  whitespace-only POST-SSE events are ignored instead of being parsed as
  JSON-RPC payloads.
- **Post-initialize Streamable HTTP requests tolerate missing protocol-version
  headers** — once a session has negotiated a protocol version, TurboMCP keeps
  using that session version for later requests that omit
  `MCP-Protocol-Version`, matching tolerant rmcp/Codex startup behavior.
- **Hidden-only visibility profiles still advertise operation capabilities** —
  hidden-but-callable tools, resources, and prompts no longer disappear from the
  initialize capability surface just because they are omitted from list
  responses, including when visibility layers are wrapped by middleware or
  mounted into composite handlers.
- **Visibility clone/build patterns no longer share tag filter mutations** —
  cloning a `VisibilityLayer` before applying global tag filters now behaves
  like exact-name rules: builder mutations on the clone do not mutate the
  original layer's visibility profile.
- **Registry-backed dispatch preserves first-listed duplicate metadata** —
  malformed handlers that advertise duplicate component identifiers keep the
  previous first-match authorization behavior instead of letting the registry's
  map representation silently prefer the last duplicate.

## [3.1.4] - 2026-05-08

Patch release: MCP compliance hardening focused on the 2025-11-25 and
2025-06-18 stable protocol surfaces, Streamable HTTP/SSE bidirectionality,
resource template fidelity, version adaptation, and regression coverage.

### Added

- **Streamable HTTP/SSE server-initiated request support** — initialized HTTP
  sessions now attach an `McpSession` to request contexts, so
  `ctx.sample(...)`, `ctx.elicit_form(...)`, `ctx.elicit_url(...)`, and
  `ctx.notify_client(...)` can send JSON-RPC requests or notifications over SSE
  and correlate client POSTed responses back to the original handler.
- **`resources/templates/list` support across server, client, macros, and
  proxy paths** — handlers, routing, generated servers, backend introspection,
  and proxy forwarding now expose resource templates as first-class MCP
  resources rather than dropping or flattening them.
- **Stable schema/method parity regression coverage** — server tests now compare
  supported version-adapter methods directly against the embedded stable MCP
  schemas to catch missing method wiring during future spec updates.

### Changed

- **Protocol negotiation is explicit for stable versions** — 2025-11-25 remains
  the preferred stable version, while 2025-06-18 compatibility is retained
  through version adapters that strip newer response fields where required.
- **Release-facing metadata now targets 3.1.4** — workspace manifests, internal
  crate dependency pins, lockfile entries, install snippets, README examples,
  and package-facing migration docs identify the patch release consistently.

### Fixed

- **HTTP/SSE sampling, elicitation, and roots flows no longer time out after
  valid client responses** — client JSON-RPC responses posted with the active
  `Mcp-Session-Id` resolve pending server-initiated requests immediately,
  including rejected sampling responses.
- **Normal POST-only HTTP clients remain compatible** — ordinary client-to-server
  JSON-RPC requests continue to work without requiring an SSE subscriber or
  server-initiated request handling.
- **Client resource template APIs preserve full metadata** — `ResourceTemplate`
  responses retain `uriTemplate`, `name`, `title`, `description`, `mimeType`,
  `icons`, `annotations`, and `_meta` instead of reducing templates to strings.
- **Proxy resource template forwarding preserves backend data** — proxy
  introspection and `resources/templates/list` forwarding now keep template
  metadata intact and emit the spec field name `resourceTemplates`.

## [3.1.3] - 2026-04-29

Patch release: follow-on exhaustive audit of lower-to-upper layers, focusing on
JSON-RPC correctness, stream framing robustness, deprecated transport surface
removal, dependency freshness, and active documentation/scaffold alignment.

### Security

- **JSON-RPC version validation is now strict on inbound core routing** — requests
  whose `jsonrpc` member is missing or not exactly `"2.0"` are rejected before
  handler dispatch.
- **OpenAPI URL fetches validate before network access** — URL inputs are parsed
  and SSRF-checked before the HTTP request is built, with a bounded request
  timeout.
- **Server/proxy HTTP and WebSocket frontends enforce configured limits and
  origin checks** — HTTP request bodies honor `ServerConfig.max_message_size`,
  WebSocket upgrade paths validate `Origin`, and proxy browser frontends retain
  auth/origin enforcement after migrating off deprecated adapters.
- **DPoP replay detection now rejects duplicates before cache eviction** — the
  in-memory nonce tracker checks for replay while holding the write lock, so a
  saturated cache cannot evict the duplicate before detection. Redis-backed
  duplicate nonce detection now maps to the dedicated replay error as well.
- **DPoP JWK validation rejects private key material** — public JWK headers
  containing a private `d` member are rejected, while interoperable public EC
  JWKs that omit `use` are accepted as signature keys.
- **WASM streamable HTTP session headers validate without panicking** — invalid
  `Mcp-Session-Id` headers now return `400 Bad Request` instead of constructing
  unchecked session IDs.

### Changed

- **Proxy frontends migrated to supported server transports** — runtime and CLI
  serving paths now use `turbomcp-server` HTTP/WebSocket plumbing instead of the
  removed `turbomcp-transport::axum` compatibility layer.
- **CLI scaffolds and active docs now target current public APIs** — generated
  examples use the current crate version and supported resource/tool patterns,
  and active README/migration guidance no longer points new users at deprecated
  surfaces.
- **Release-facing metadata now targets 3.1.3** — workspace manifests, internal
  crate dependency pins, lockfile entries, install snippets, README examples,
  and package-facing migration docs identify the patch release consistently.
- **Declared dependencies refreshed to latest available releases** — workspace
  manifests now target current direct dependency versions, including `reqwest`
  0.13.3, `tower-http` 0.6.9, `metrics` 0.24.5,
  `metrics-exporter-prometheus` 0.18.3, `serde_with` 3.19, `redis` 1.2.1,
  `signature` 3.0, `utoipa` 5.5, `wasm-bindgen` 0.2.120, and
  `js-sys`/`web-sys` 0.3.97. `cargo outdated --workspace --root-deps-only`
  reports all direct dependencies current after the refresh.

### Removed

- **Deprecated `turbomcp-transport::axum` subtree deleted** — callers should use
  `turbomcp_server::transport::http`, `McpServerExt::run_http`, or
  `McpServerExt::into_axum_router`.
- **Deprecated transport and client shims removed** — `StreamingTransport`,
  `TransportType::Grpc` / `TransportType::Quic`, no-op WebSocket compression/TLS
  builders, the no-op gRPC TLS client config field, and
  `turbomcp-client::sampling::ServerInfo` are gone.

### Fixed

- **SSE and streaming decoders handle edge framing cases** — CRLF events,
  whitespace-only lines, trailing newlines, empty `data:` events, sticky
  overflow states, and `last_event_id` propagation now behave consistently.
- **SSE incremental parsing handles split UTF-8 sequences** — partial multibyte
  code points are buffered across `feed()` calls instead of being dropped or
  corrupting subsequent events.
- **JSON-RPC error classification and capping tightened** — `standard_kind()`
  only reports the five JSON-RPC standard errors, while error `data` capping now
  recurses through arrays as well as objects.
- **JSON-RPC response payload validation is presence-aware** — `result: null`
  is now accepted as a valid success response, while responses with both
  `result` and `error` or neither member are rejected.
- **JSON-RPC request parsing validates IDs and preserves notification
  semantics** — inbound request IDs must be strings or integer numbers; `null`,
  fractional, boolean, array, and object IDs are rejected as invalid requests.
  Successful method notifications no longer produce JSON-RPC success responses,
  while parse/invalid-request errors with unknown IDs still serialize correctly.
- **`params: null` remains compatible with absent params** — explicit JSON
  `null` params deserialize as `None` rather than a structured parameter value.
- **Spec optional fields are represented accurately** — cancellation
  notifications accept missing `requestId`, resource subscribe/unsubscribe/update
  notifications include optional `_meta`, and client logging no longer assumes a
  cancellation id is always present.
- **Elicitation mode parsing is strict and URL error codes are consistent** —
  unknown or non-string modes now fail deserialization, and
  `URLElicitationRequiredError` uses the same `-32042` code as the core error
  taxonomy.
- **`alloc`-only builds keep compiling** — missing `alloc` imports in the
  bottom-level type crates were restored and checked under no-default-features
  configurations.
- **The transports demo is warning-free across feature sets** — transport list
  construction no longer requires a mutable binding when only the base transport
  is enabled.
- **Validation utilities avoid duplicate work and retry edge cases** —
  validation dispatch no longer runs duplicate checks for the same value, and
  `retry_with_backoff(max_attempts = 0)` now performs the initial attempt.
- **Active API docs and rustdoc links align with the current public surface** —
  core/gRPC references no longer advertise removed imports or client methods,
  proxy README package links no longer target ignored local notes, and rustdoc
  now passes with warnings denied.
- **Examples and demo documentation match current runnable APIs** — STDIO
  examples now show complete MCP initialization flows, transport examples use
  the required client features, a Unix server/client pair is documented and
  compiled, proxy schema export has a no-backend mock mode, and stale unsupported
  file-based config examples were removed.

## [3.1.2] - 2026-04-27

Patch release: MCP 2025-11-25 spec-compliance gaps closed (cancellation routing,
missing methods, Tasks API typed routing), security hardening across
HTTP/WebSocket/Telemetry/Proxy/OpenAPI frontends, and a refactor wave that
swaps several hand-rolled subsystems for battle-tested crates (`governor`,
`backon`, `serde_norway`, `which`).

### Added

- **MCP method routing for `resources/subscribe`, `resources/unsubscribe`, `logging/setLevel`, `completion/complete`** — `crates/turbomcp-core/src/{handler,router}.rs`. Pre-3.1.2 the four methods fell through to `-32601 Method not found` even when the server advertised the matching capability. The `McpHandler` trait gains default impls returning `capability_not_supported`; servers opting into `resources.subscribe` or the `logging` capability MUST override.
- **`notifications/cancelled` actually cancels in-flight handlers** — `crates/turbomcp-server/src/transport/{line,channel,websocket}.rs`. Each non-init request gets a fresh `CancellationToken` installed into its `RequestContext` and registered in a per-connection `request_id → token` map; receipt of `notifications/cancelled` looks up the token and calls `.cancel()`. Handlers that periodically check `ctx.is_cancelled()` (or consume cancellable futures) now stop runaway work as soon as the client signals. The websocket transport additionally now spawns each handler on its own task so the receive loop can deliver the cancellation while a handler is mid-flight.
- **`Client::cancel_request(&id, reason)`** and automatic `notifications/cancelled` on per-request timeout — `crates/turbomcp-client/src/client/{dispatcher,protocol,operations/connection}.rs`. Per spec §Cancellation, callers SHOULD signal abandonment so the server can stop work.
- **`MessageDispatcher::wait_for_response_guarded` returns an RAII `WaiterGuard`** — `Drop` removes the entry from `response_waiters` if the awaiting future is dropped mid-flight (`tokio::select!`, `tokio::time::timeout`, structured-concurrency abort). Pre-3.1.2 long-lived clients with many cancelled requests slowly accumulated `oneshot::Sender`s in the dispatcher map until shutdown.
- **`ClientRequest` enum gains the Tasks API (SEP-1686)** — `crates/turbomcp-protocol/src/types/requests.rs`. New `TasksGet` / `TasksResult` / `TasksList` / `TasksCancel` variants per `schema.ts:2520-2527`. Param types already lived in `types::tasks`; this wires the typed routing enum so callers stop falling back to ad-hoc `serde_json::Value`.
- **`ServerNotification` / `ClientNotification` updated for bidirectional notifications** — `ServerNotification` adds `ElicitationComplete` and `TaskStatus`; `ClientNotification` adds `Cancelled` and `TaskStatus` per `schema.ts:2535,2562-2570`.
- **`URLElicitationRequiredError` type** — `crates/turbomcp-protocol/src/types/elicitation.rs`. Carries `url`, `description`, `elicitation_id`, with `ERROR_CODE = -32001`.
- **`ErrorKind::UrlElicitationRequired` variant** — pre-3.1.2 `ErrorKind::from_i32(-32042)` collapsed into `CapabilityNotSupported`. Now has a dedicated variant with `http_status` 403.
- **`OpenApiProvider::with_auth_provider(...)`** — new `AuthProvider` trait lets callers inject credentials matching each operation's `SecurityRequirement`s. Operation-level `security` overrides spec-level (an explicit empty list disables auth). Tools/resources surface requirements in `meta["security"]` and `meta["securitySchemes"]` so MCP clients can detect auth without re-fetching the spec.
- **`OpenApiProvider::from_spec` seeds `base_url` from `spec.servers[0].url`** — pre-3.1.2 the field was always `None`, so any tool call without a prior `with_base_url(...)` returned `OpenApiError::NoBaseUrl`.
- **`OAuthProvider::new(config, store)` (WASM) requires a `SharedTokenStore` parameter** — `crates/turbomcp-wasm/src/auth/provider/mod.rs`. Named `OAuthProvider::with_memory_store(config)` exists for tests/local dev so the durable-storage trade-off carries into code review. Pre-3.1.2 the default constructor silently installed `MemoryTokenStore`, and a Cloudflare Workers deploy that forgot `with_store(...)` would lose every token on isolate restart.
- **Proxy origin allowlist + CORS on HTTP/WebSocket frontends** — `crates/turbomcp-proxy/src/runtime/security.rs`. `RuntimeProxyBuilder::with_allowed_origins([...])` and the new repeatable `--allowed-origin` CLI flag install an `origin_guard` middleware that rejects any request carrying an `Origin` header not on the allowlist (literal `null` always rejected). Empty allowlist (default) refuses every browser-issued request. Server-to-server clients without `Origin` are unaffected.
- **`BackendTransport::Http.endpoint_path` field + `--backend-path` CLI flag** — `crates/turbomcp-proxy/src/{config,proxy/backend,cli/args}.rs`. Backends mounting MCP at a non-default path (e.g. `/api/mcp`) can now be proxied; pre-3.1.2 `/mcp` was hardcoded.
- **`ProxyError::Backend` carries the upstream JSON-RPC code** — `ProxyError::backend_with_code(msg, code)` and `ProxyError::upstream_jsonrpc_code()`. Each `BackendConnector` method captures `e.jsonrpc_error_code()` and threads it through; the REST adapter's tool-call error path replaces hardcoded `-32603` with `e.upstream_jsonrpc_code().unwrap_or(-32603)`. Frontend retry/decision logic that keys off codes (`-32601` → don't retry, `-1` → surface to user) now sees the real upstream code instead of a flattened `-32603`.
- **`OriginConfig::production(allowed_origins)` constructor + `is_dev_permissive()` predicate** — lets callers refuse to bind a non-loopback address (or at least log a `WARN`) when their config is the dev default.
- **`MessageRouter::set_default_handler` / `clear_default_handler`** — the `default_handler` field already existed but had no setter, so it was permanently `None`.
- **`Client::is_initialized()` accessor** — callers no longer need to pattern-match on `Error::invalid_request("Client not initialized")` to detect state.
- **`JsonRpcError` predicates filled out** — `is_method_not_found`, `is_invalid_params`, `is_internal_error`, `is_server_error`, and `standard_kind() -> Option<JsonRpcErrorCode>`. Callers can stop matching on raw `e.code() == -32601` magic numbers.
- **`ProtocolVersion::is_any_draft()`** — `is_draft()` only matched the named `Self::Draft` variant; future drafts routed to `Unknown(_)` would surprise callers gating on draft-only behaviour.
- **`LoggingMessageNotification` alias** — adopts the spec name; `LoggingNotification` retained for back-compat.
- **`TaskStatusNotification.lastUpdatedAt: Option<String>`** — added per `schema.ts:1490`. Pre-3.1.2 the field was silently dropped on deserialize.
- **`PrimitiveSchemaDefinition::String/Number/Integer` gain spec-required `default` field** — per MCP 2025-11-25 schema.ts:2250-2280.
- **`OriginValidation::validate_strict`** (`turbomcp-transport-streamable`) — fail-closed origin validation alongside the existing permissive `validate`.
- **`TransportEventEmitter::dropped_events()` counter** — pre-3.1.2 events overflowing the 500-slot channel were silently swallowed by `try_send` + `let _ =`.
- **`turbomcp-core::router::parse_request_from_value`** — line transports (STDIO/TCP/Unix) now parse incoming JSON once instead of twice; saves a full parse on the hottest server path.
- **`CompletionData::validate()` + `MAX_COMPLETION_VALUES` const** — enforces the 100-item cap that the rustdoc claimed but did not check.
- **`MessageCompressor::with_max_decompressed_size`** override on the default 16 MiB cap (see Security).
- **`BidirectionalTransport::with_max_correlations`** override on the default 1024 cap (see Security).

### Changed

- **`ProgressNotification` aligned with the spec** — `crates/turbomcp-protocol/src/types/{logging,core}.rs`, `context/rich.rs`. Per `schema.ts:23,1551-1561` the token is `string | number` and `progress`/`total` are JSON numbers (floats). New `pub type ProgressToken = MessageId`. `RichContextExt::report_progress*` now takes `f64` / `Option<f64>` and `impl Into<ProgressToken>`. **Public API change**: callers passing `u64` need to convert (`50` → `50.0`).
- **`JsonRpcResponsePayload` enforces JSON-RPC §5 mutual exclusion** — `crates/turbomcp-protocol/src/jsonrpc.rs`. Replaces the `#[serde(untagged)]` derive (which silently picked `Success` on `{ "result": ..., "error": ... }`, dropping the error) with a custom `Deserialize` impl requiring *exactly one* of `result` / `error`. `Serialize` still uses the untagged shape so the wire format is unchanged.
- **`JsonRpcError` size-capped at 1 KiB** — error `message` (and string-typed `data` fields) bounded with a `…[truncated, N bytes elided]` suffix so naive `JsonRpcError::invalid_params(&raw_input)` calls cannot amplify oversized client payloads back over the transport. New `parse_message_typed` distinguishes top-level batch arrays (`-32600 Invalid Request`, stable reason `"JSON-RPC batches are not supported in MCP 2025-11-25"`) from generic parse errors.
- **`_meta` typed consistently** — across `wire.rs` types (`InitializeRequest`, `InitializeResult`, `CallToolResult`, `GetPromptResult`) switched from `Option<Value>` to `Option<HashMap<String, Value>>`, rejecting non-object values per spec. Field renamed `_meta → meta` with `#[serde(rename = "_meta")]` to clear the `clippy::pub_underscore_fields` lint.
- **`validate_string_format("uri", …)` requires absolute URI** — uses `url::Url::parse`. Pre-3.1.2 it accepted bare paths starting with `/`, so `/etc/passwd` passed validation as if it were a `Resource.uri`.
- **`StateManager` uses `parking_lot::RwLock`** — `crates/turbomcp-protocol/src/state.rs`. Pre-3.1.2 a panic in any writer would silently disable `set` / `clear` / `import` for every subsequent call (poisoned `std::sync::RwLock`).
- **`SessionManager::start()` is idempotent** — pre-3.1.2 the `cleanup_timer` field guard only protected the field assignment, not the `tokio::spawn`, so a second `start()` leaked a parallel cleanup loop on the same `DashMap`.
- **Path validation split into syntactic vs filesystem** — new `validate_path_syntactic` for textual checks (null bytes, URL-encoded traversal, Unicode lookalikes); `validate_path` chains it before `canonicalize`. Callers that need "validate before write" no longer hand-roll the syntactic half. `decode_url_encoded` now loops to a fixed point (cap 8 passes) instead of being hard-capped at 2, so triple-and-deeper-encoded payloads (`%25252e`) no longer slip past.
- **`ConnectionCounter::try_acquire_arc` CAS loop is unbounded** — the 1000-iteration cap produced false-alarm `tracing::error!` logs under genuine `accept()` storms; unbounded CAS guarantees forward progress.
- **`CompositeHandler::match_prefix` is alloc-free** — direct byte comparison replaces the per-iteration `format!("{prefix}{sep}")` allocation.
- **`TurboTransport::transport_type/endpoint` are lock-free** — pre-3.1.2 both fell back to `try_lock()` and on contention returned `TransportType::Stdio` (a fabricated value) and `None`. The values are immutable for the wrapper's lifetime so they are now snapshotted at construction.
- **`SessionSecurityManager::validate_session` holds the lock across rotation** — pre-3.1.2 a concurrent `validate_session` observing the *old* id could succeed mid-rotation. Rotation now runs as one continuous critical section.
- **`HealthStatus` gains `Recovering` / `Degrading` variants** — pre-3.1.2 below-threshold success and below-threshold failure both reported `Unknown`, hiding the direction of motion from dashboards.
- **`SessionManager::start_health_monitoring` no longer holds the write lock during pings** — snapshots `(id, client Arc)` pairs under a read lock, releases it, pings each in parallel via `JoinSet`, then reacquires the write lock just long enough to apply state transitions.
- **Client experimental Tasks methods gate on `initialized`** — `get_task` / `cancel_task` / `list_tasks` / `get_task_result` now return `invalid_request("Client not initialized")` if called before `initialize()`.
- **Email and date format validation hardened** — email requires a domain with two labels with no empty segments (rejects `a@b.`, `@.`, `.@.`); date validation uses `chrono::NaiveDate::parse_from_str` so `9999-13-99` is rejected on month/day range.
- **Telemetry `log_level` default flipped from `"info,turbomcp=debug"` to `"info"`** — pre-3.1.2 `TelemetryConfig::default().init()` silently turned on DEBUG logs across every workspace crate in production. `RUST_LOG` still overrides via `EnvFilter::try_from_default_env()`.
- **Prelude `ClientCapabilities` collision resolved** — the `client-integration` re-export aliases `turbomcp_client::ClientCapabilities` to `ClientCapsConfig` so it doesn't shadow `turbomcp_protocol::ClientCapabilities` at the crate root.
- **`turbomcp-cli::transport::create_stdio_transport` honors shell quoting** — replaces `split_whitespace` with `shell_words::split`. Paths with spaces and `bash -c "…"` wrappers now parse correctly.
- **OpenAPI parser falls back to YAML on `{`-prefixed inputs that fail JSON parsing** — catches flow-style YAML documents. `reqwest::Client::builder().build()` failures are now `expect`'d instead of silently downgrading to `Client::new()` (which would have lost the user's configured timeout).
- **OpenAPI: `ExtractedOperation.response_schema`** populated from the first 2xx `application/json` response (with `$ref`s inlined), surfaced as MCP `Tool::output_schema`.
- **OpenAPI `lookup_ref` follows reference chains up to 10 levels with cycle detection** — pre-3.1.2 only one level of indirection was followed, so `Foo → Bar → Baz` chains broke at the second hop.
- **WASM `is_valid_content_type` requires a `Content-Type` header on POST** — silently accepting missing `Content-Type` contradicted the file-level docstring. `MemorySessionStore`/`MemoryStore::store_event` for unknown sessions now logs a warning so the silent no-op is observable.
- **WASM `OAuthProvider` no longer advertises `jwks_uri` until `handle_jwks` publishes keys** — pre-3.1.2 the metadata pointed at an endpoint returning an empty key set.
- **`MCP_PROTOCOL_VERSION` re-exports `turbomcp_protocol::PROTOCOL_VERSION`** — pre-3.1.2 the proxy duplicated the string constant (drift risk).
- **`turbomcp-client` log lines stripped of emoji prefixes** — `🛑 / ✅ / ❌ / 📤 / 🔄 / 📋 / ⚠️` removed for structured-log destinations. `send_response` log levels demoted: full payload only at `trace!` (with explicit "may contain sensitive data" annotation), size+id and success at `debug!`.
- **`AutoApprovingUserHandler::new()` emits a `tracing::warn!` at construction** — its development-only nature is now auditable in deployed logs.
- **`turbomcp-server::router::clientInfo` validation** — `clientInfo.name` and `clientInfo.version` reject empty/whitespace-only/control-character/over-128-char values to defang log injection / telemetry noise. `validate_protocol_header` rejects post-init requests missing the `Mcp-Protocol-Version` header.
- **`turbomcp-grpc::convert::encode_json_map` no longer panics on `serde_json::to_vec` failure** — replaced `expect(...)` with `unwrap_or_else` + `tracing::warn!` + `b"null"` fallback.
- **`turbomcp-http::RetryPolicy::Exponential` jitter sourced from `fastrand` per-instance** — pre-3.1.2 every client computing a retry on attempt N produced the same delay, defeating the thundering-herd defence.
- **`turbomcp-websocket::bidirectional::stop_correlation` log level demoted** — non-existent correlations are now `debug!` instead of `warn!`; the race against timeout cleanup is normal.
- **`turbomcp-cli::dev::is_command_available` uses the `which` crate** — pre-3.1.2 it shelled out to the Unix-only `which` binary; on Windows the call always returned `false`.
- **`turbomcp-transport-traits` hygiene** — `TransportMessageMetadata::with_ttl` now saturates at `u64::MAX` instead of silently truncating `u128 → u64`. `TransportMessage::is_compressed` no longer reports `true` for `encoding: "identity"` (HTTP "no compression" tag); now matches against `gzip`/`br`/`brotli`/`deflate`/`zstd`/`lz4`.
- **`turbomcp-types::validate_uri_template`** also checks RFC 6570 expression-body shape (rejects `{}`, `{1abc}`, `{ }`, `{foo bar}`) instead of only checking brace balance.
- **`turbomcp-core::from_rpc_code` delegates to `ErrorKind::from_i32`** — the two canonicalization paths now agree on `-32042` (URL elicitation required); `ErrorKind::Serialization` maps to `-32603` (Internal) on the wire instead of colliding with `InvalidParams`. The `Json<T>` JSON-encoding logic in `IntoToolResponse`/`IntoToolResult` is deduplicated into `encode_json_for_tool`.
- **WebSocket retry/reconnect uses `backon`** — `crates/turbomcp-websocket/src/{bidirectional,connection,elicitation}.rs`. `send_request_with_retry` and `send_elicitation_with_retry` adopt `ConstantBuilder`; `reconnect` adopts `ExponentialBuilder` honoring `initial_delay` / `max_delay` / `backoff_factor` / `max_retries`. `reconnect` also snapshots its config up front so the `parking_lot::Mutex` is no longer held across `await`. Behavior preserved.
- **Rate limiting backed by `governor` (GCRA, lock-free)** — `crates/turbomcp-auth/src/rate_limit.rs` and `crates/turbomcp-transport/src/axum/middleware/rate_limit.rs`. Replaces bespoke sliding-window/token-bucket implementations with per-endpoint keyed `governor` limiters over a `DashMap`, removing a global write-lock hot path. Public API on `RateLimiter` preserved (`check`/`record`/`get_usage`/`reset`/`reset_all`); `get_usage` now reports the configured limit (GCRA does not expose a non-consuming counter); `cleanup_interval` is advisory. Axum middleware surfaces `X-RateLimit-Limit` / `X-RateLimit-Burst` headers.
- **CLI / OpenAPI migrated from `serde_yaml` to `serde_norway`** — `serde_yaml` is unmaintained; `serde_norway` is a drop-in maintained fork.
- **WASM handler trait bounds split on `target_arch`** — native targets keep `Send + Sync` on tool/resource/prompt handler aliases; `wasm32` (single-threaded) drops them so handlers composed of `!Send` futures (e.g. `worker::Request`) compile cleanly.
- **`RichContextExt` uses `MaybeSend` bounds** — `debug` / `info` / `warning` / `error` / `log` / `report_progress*` replace `Send` bounds with `MaybeSend` so the trait compiles on `wasm32`.
- **`turbomcp-macros::ToolAttrs::parse` rejects unknown keys** — pre-3.1.2 a typo like `descriptio = "..."` was silently dropped, leaving the resulting tool with the default description and no diagnostic.
- **`#[server(transports = "stdio")]` shows the deprecation message first** — pre-3.1.2 a v2 string-form caller hit a generic `expected '['` diagnostic before the migration guidance.
- **`turbomcp-wasm-macros::ComponentAttrs::parse` returns `syn::Result`** — unknown keys and non-string-literal values for `description`/`version` now produce `syn::Error` instead of silently defaulting.

### Removed

- **`turbomcp-protocol::error_utils` deleted** — the module was a `Result<T, String>` shim from the v1 era with zero non-self consumers; every modern call site uses the unified `McpError`.
- **`turbomcp-proxy::config::ProxyConfig` and `IdMappingStrategy`** — both had zero non-self consumers and misled API readers into thinking the proxy honored `session_timeout` / `max_sessions` / `request_timeout` knobs.
- **`turbomcp-types`: inert `schema = ["dep:schemars"]` feature and unused `schemars` workspace dep removed** — `alloc` and `experimental-tasks` features documented as currently-decorative.

### Fixed

- **Bidirectional correlation: requests now match on JSON-RPC `id`** — `crates/turbomcp-transport/src/bidirectional.rs`. `send_request` / `send_server_request` previously inserted a fresh-`Uuid` correlation key locally while sending the caller's payload unchanged on the wire, and the response path looked for a top-level `correlation_id` field that JSON-RPC peers never produce. Net effect pre-3.1.2: every request would time out instead of matching, even on a healthy connection. Now the correlation key is the JSON-RPC `id` extracted from the outgoing payload (rendered as a string so `42` and `"42"` share a namespace).
- **`ServerTransportManager`: no-op dispatch replaced with real fan-out** — `crates/turbomcp-transport/src/server.rs`. `broadcast_to_all`, `send_server_request`, and `send_to_client` previously logged a warning, returned `NotAvailable`, and threw away `TransportMessage` arguments — even though `supports_server_requests()` returned `true`. Implementations now actually dispatch through the underlying transport (snapshotting `Arc`s under the read lock and releasing it before awaiting the send so a long round-trip doesn't block `add_client` / `remove_client`).
- **TCP / Unix transports: non-UTF-8 payloads rejected** — pre-3.1.2 outbound payloads were `String::from_utf8_lossy`'d into the wire, mangling unexpected bytes into U+FFFD and silently corrupting the JSON-RPC frame. Now `std::str::from_utf8` propagates `SerializationFailed` so the bug surfaces at the call site.
- **`turbomcp-transport::child_process` stderr task tracked** — pre-3.1.2 the stderr drain task was bound to `_stderr_task` and dropped immediately, so `stop_process` couldn't abort it on shutdown — it relied on stderr-EOF after `kill_on_drop`. New `_stderr_task` field on the transport and explicit `.abort()` calls in `stop_process` for stdin/stdout/stderr drain tasks.
- **`turbomcp-client::Client::connect_tcp` rustdoc clarifies DNS limitation** — implementation parses via `SocketAddr::from_str` which rejects DNS hostnames. Doc states callers must provide a numeric `SocketAddr` (use `tokio::net::lookup_host` to resolve first).
- **`turbomcp-telemetry::TelemetryGuard::drop` mirrors tracer-provider shutdown errors to `eprintln!`** — `Drop` may run after the tracing subscriber is deinitialized, in which case the structured log vanishes.
- **`turbomcp-wasm::wasi::transport::JsonRpcResponse::is_valid_version`** — new helper enforces the spec-required `"2.0"` for callers that want strict validation.
- **`turbomcp-wasm::auth::jwt::JwtConfig::leeway_seconds` semantics documented inline** — the asymmetric `now > exp + leeway` (`exp` check) vs `now + leeway < nbf` (`nbf` check) form is correct (both extend the validity window outwards) but at-a-glance reads as a typo. Inline comments now explain the symmetry.
- **`BackendConnector::new`'s tautological parse cleaned up** — `"127.0.0.1:0".parse().unwrap_or_else(|_| "127.0.0.1:0".parse().unwrap())` replaced with `SocketAddr::from(([127, 0, 0, 1], 0))`.
- **`turbomcp-proxy::runtime::is_localhost` accepts both bracketed and unbracketed IPv6** — normalizes by stripping `[` / `]` once before comparison.
- **`Session::new` / `Session::touch` / `StoredEvent::new` warn on `SystemTime` failure** — pre-3.1.2 these silently `unwrap_or(0)`'d, treating the session as instantly expired without any operator signal. New `now_millis_warn()` helper.
- **`From<String>` / `From<&str>` for `SessionId`** rustdoc now flags panic-on-spec-violation behaviour so callers handling untrusted input (`Mcp-Session-Id` header) reach for `try_from_string` instead.
- **PKCS#11 HSM init adapts to `cryptoki` 0.10** — `crates/turbomcp-dpop/src/hsm/pkcs11.rs`. Replace `CInitializeArgs::OsThreads` with explicit `CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)` so the PKCS#11 library uses native OS locking for thread-safe session pooling. `AuthPin::new` now takes a `SecretString` — wrap the user PIN with `.into()`.
- **`turbomcp-protocol` adapts to `msgpacker` 0.7** — `crates/turbomcp-protocol/src/message.rs`. `msgpacker` 0.7 replaces the `Extend<u8>` pack target with `bytes::BufMut`; the `JsonValue` packer now uses `put_u8` / `put_u16` / `put_u32` accordingly.
- **`turbomcp-transport-streamable` adapts to `getrandom` 0.4** — `crates/turbomcp-transport-streamable/src/session.rs`. Switch from `getrandom::getrandom(&mut bytes)` to `getrandom::fill(&mut bytes)`; doc comments reference the `wasm_js` backend feature.
- **`alloc` gate widened in `turbomcp-transport-streamable`** — `crates/turbomcp-transport-streamable/src/lib.rs`. Switch the `extern crate alloc` cfg from `feature = "alloc"` to `not(feature = "std")` so `no_std` builds without an explicit alloc feature still pull `alloc` in.
- **`turbomcp-wasm` token store hashing** — `crates/turbomcp-wasm/src/wasm_server/durable_objects/token_store.rs`. Replace `format!("tok_{:x}", result)` with a manual hex writer over the digest bytes; `sha2` 0.11's `GenericArray` no longer implements `LowerHex` directly.
- **WASM OAuth provider tidy-up** — `crates/turbomcp-wasm/src/auth/provider/{crypto,mod}.rs`. Drop an unused `wasm_bindgen` prelude import; pull in `base64::Engine` / `url::form_urlencoded` for OAuth helpers; document the `RateLimitResult::{Allowed, Exceeded}` variant fields.

### Security

- **HTTP transport: cross-origin redirect with bearer token closed** — `crates/turbomcp-http/src/transport.rs`. When `auth_token` is configured, the reqwest client is now built with a custom redirect policy that follows redirects only to the same `Origin`. Pre-3.1.2 reqwest's default `limited(10)` policy preserved the `Authorization: Bearer …` header across cross-origin redirects, leaking the token to whatever third-party host the server pointed at. Behaviour without an auth token is unchanged.
- **HTTP transport: SSE buffer cap added** — both the GET-SSE task and the POST→SSE response loop drop the connection when the per-event accumulator exceeds `LimitsConfig.max_response_size` (default 10 MiB). Pre-3.1.2 a buggy or malicious server could stream gigabytes without ever emitting `\n\n` and OOM the client.
- **WebSocket transport: configured `max_message_size` enforced on the wire** — both initial connect and reconnect paths now call `connect_async_with_config` with a `WebSocketConfig` whose `max_message_size` / `max_frame_size` mirror the user's config (default 16 MiB). Pre-3.1.2 these calls used `connect_async(url)`, which silently inherited tungstenite's ~64 MiB default — the user's configured cap was only checked by the optional `validate_message` helper that is bypassed by `Transport::send` and never used on incoming frames.
- **WebSocket transport: phantom `enable_compression` capability stopped lying to peers** — the transport now hard-advertises `supports_compression: false`. Pre-3.1.2 the capability advertisement claimed `supports_compression: true` and `compression_algorithms: ["deflate", "gzip"]` whenever the user asked for it — no compression actually happened on the wire, so peers were misled.
- **TCP / Unix transports: server-mode broadcast warning** — `Transport::send` still fans out to every connected peer in server mode (per-connection routing is future work), but now logs a `tracing::warn!` whenever it broadcasts to >1 connection and the doc-comment explicitly documents the limitation. Multi-tenant deployments should not use these transports' server modes today; the warning makes the gap visible instead of silent.
- **Compression: decompression bombs bounded** — `crates/turbomcp-transport/src/compression.rs`. `MessageCompressor::decompress` refuses to allocate past `max_decompressed_size` (default 16 MiB). gzip / brotli reads are wrapped in `Read::take(cap+1)` and the result length is checked, so a high-ratio bomb returns `TransportError::ResponseTooLarge` instead of OOMing. LZ4 frames whose attacker-controlled size prefix exceeds the cap are rejected before any allocation.
- **Bidirectional correlation map: capped + auto-reaped** — `DEFAULT_MAX_CORRELATIONS = 1024` (insert paths return `TransportError::RateLimitExceeded` past the cap; override via `with_max_correlations`) and a background reaper task sweeps expired entries every 5 s. Pre-3.1.2 the `DashMap<String, CorrelationContext>` had no size limit and dropped requests leaked.
- **HTTP server: `X-Forwarded-For` only honoured behind trusted proxies** — `OriginValidationConfig` gains a `trusted_proxies: Vec<String>` allowlist (CIDR or bare addresses). When the immediate peer's IP is not in the allowlist, `X-Forwarded-For`, `X-Real-IP`, `CF-Connecting-IP`, and `X-Client-IP` are ignored. Pre-3.1.2 a direct client could spoof any of those headers to (a) evade per-IP rate limiting, (b) satisfy origin validation's loopback short-circuit, or (c) influence session IP-binding decisions. New `extract_client_ip_with_trust(headers, peer_ip, &trusted_proxies)` API; the unsafe `extract_client_ip` is preserved for callers behind a trusted reverse proxy with a rustdoc-flagged unsafe annotation.
- **Origin validation: `starts_with` bypass closed; allowlist canonicalized** — `validate_origin` previously matched the localhost allowlist with `origin.starts_with("http://localhost")`, accepting `http://localhost.evil.com`, `http://localhost@evil.com`, `http://localhost:8080@evil.com`, and similar smuggle forms. The allowlist itself was a raw-string `HashSet` so `https://Example.com` ≠ `https://example.com` and `https://example.com` ≠ `https://example.com:443`. Both paths now canonicalize via `url::Url::parse` into a `(scheme, host, port_or_default)` triple, with userinfo / path / query / fragment rejected outright.
- **Telemetry: span error messages truncated; high-cardinality attrs opt-out** — `mcp.error.message` is bounded by `TelemetryLayerConfig.error_message_max_len` (default 512 bytes; `0` drops the field entirely). JSON-RPC error strings routinely contain echoed user input, file paths, SQL fragments, and backend stack traces — pre-3.1.2 the layer copied them verbatim into spans exported to the OTel collector, an exfiltration path. Two new toggles, `redact_request_id` and `redact_resource_uri`, suppress per-request and client-controlled fields for cardinality-sensitive backends.
- **Telemetry: Prometheus listener defaults to `127.0.0.1`** — new `prometheus_bind_addr: Option<IpAddr>` config field; binding to a non-loopback address now emits a `WARN` log. Pre-3.1.2 the recorder hardcoded `0.0.0.0:{port}`, exposing tool/tenant/error labels on every interface to anyone who could reach the host.
- **Telemetry: `OtlpProtocol` default flipped to `Http`** — the crate ships only the HTTP/protobuf exporter; selecting `OtlpProtocol::Grpc` was silently ignored and HTTP was used regardless. Explicitly choosing `Grpc` now logs a clear warning at init pointing at the missing `grpc-tonic` exporter.
- **OpenAPI: `securitySchemes` and per-operation `security` are now propagated** — pre-3.1.2 the converted MCP tool had no way to declare auth requirements and any tool call against an authenticated upstream returned 401 unless the user manually injected headers via `with_client`. Tools/resources surface requirements in `meta["security"]` and `meta["securitySchemes"]` so MCP clients can detect auth without re-fetching the spec.
- **WASM: OAuth token store mandatory at construction** — `OAuthProvider::new(config, store)` requires a `SharedTokenStore` parameter; a Cloudflare Workers deploy that forgot `with_store(...)` would lose every token on isolate restart.
- **Proxy: backend bearer token wrapped in `SecretString` past the configuration boundary** — `BackendTransport::Http.auth_token` is now `Option<SecretString>` (redacted in `Debug`, zeroed on drop). `BackendConnector::new`'s `info!("Creating backend connector: {:?}", config.transport)` was the concrete leak path: the bearer was printed verbatim at INFO level. The log now emits only the transport-kind discriminant via a new `backend_transport_kind` helper.
- **Proxy: HTTP/WebSocket frontends enforce Origin allowlist + CORS** — new `origin_guard` axum middleware rejects any request carrying an `Origin` header that is not on the allowlist (literal `null` always rejected). Empty allowlist refuses every browser-issued request — server-to-server clients without `Origin` are unaffected. Pre-3.1.2 the proxy's primary ingress had neither check, so a malicious page in any browser could target a localhost-bound proxy carrying full session capability.
- **Axum subtree: JWT introspection logs SHA-256 prefix instead of token prefix** — `tracing::warn!` now reports the first 4 bytes of the SHA-256 digest of the token rather than the literal first 8 chars; structured-prefix bearers (`sk-…`, version markers) no longer leak useful entropy to log sinks.
- **Axum subtree: explicit `-32600 Invalid Request` for batch JSON-RPC** — handler now accepts `Json<serde_json::Value>` and returns the spec-stable batch-deprecation reason; previously a top-level array failed at axum's deserializer with a generic 400.
- **`turbomcp-auth::DcrClient` redacts `initial_access_token` in `Debug`** — pre-3.1.2 the derived `Debug` printed the IAT (a bearer credential) verbatim.
- **`turbomcp-auth::JwtValidator` logs SHA-256 prefix instead of raw subject claim** — pre-3.1.2 the successful-validation `debug!` line logged the raw `sub` claim (a per-user identifier and PII in many deployments). Now logs the first 4 bytes of `Sha256(sub)` as `sha256:xxxxxxxx`.
- **`turbomcp-dpop`: `DEFAULT_CLOCK_SKEW_SECONDS = 60` (was 300)** — combined with a 60s proof lifetime the prior effective acceptance window was 6 minutes; now defaults to 60 s for an effective 2-minute acceptance window per RFC 9449 §11.1's recommendation. The 5-minute upper bound is preserved as the explicit cap.
- **`turbomcp-transport::security::AuthConfig` zeroes API keys on Drop** — new `Drop` impl drains the `HashSet<String>` and calls `zeroize::Zeroize::zeroize` on each key before the allocation is released.

### Chore

- **Workspace dependency bumps** — `Cargo.toml`, `Cargo.lock`. Notable: `tokio` 1.52, `futures` 0.3.32, `hyper` 1.9, `axum` 0.8.9, `tokio-tungstenite` 0.29, `jsonschema` 0.46, `msgpacker` 0.7, `rand` 0.10, `sha2` 0.11, `wasm-bindgen` 0.2.118, `web-sys` 0.3.95, `wit-bindgen` 0.57, `worker` 0.8, `hashbrown` 0.17, `cryptoki` 0.10, `getrandom` 0.4. Per-crate manifest bumps align with the workspace.
- **New workspace deps:** `governor` 0.10 (rate limiting), `backon` 1.6 (retry/backoff), `which` 8.0 (cross-platform binary lookup), `shell-words` (CLI quoting), `fastrand` (per-instance jitter), `zeroize` (API-key wipe), `sha2` on `turbomcp-transport` (hashed log prefixes).
- **`turbomcp-auth`:** `dashmap` is now always-on (no longer behind `mcp-cimd` / `mcp-oidc-discovery`).
- **`turbomcp-wasm`:** add `urlencoding` dep and `demo-oauth` feature; pin `getrandom` 0.4 with `wasm_js` for `wasm32-unknown-unknown`.
- **`turbomcp-protocol`:** scope `tokio` to `rt`/`time`/`sync`/`macros` only (non-workspace entry to allow `default-features = false`); drop unused `ahash` dep.
- **Tests:** drop `#[cfg(feature = "experimental-tasks")]` guards on `Capabilities { tasks: None }` in protocol tests — the field is unconditional in the consolidated types.
- **`deny.toml`:** drop `OpenSSL` license allow and stale RUSTSEC ignores (`paste`, `proc-macro-error`); both are no longer pulled.

## [3.1.1] - 2026-04-21

Patch release consolidating canonical types, hardening filesystem path handling,
and cleaning up deprecated surfaces left over from 3.1.0.

### Security

- **Symlink-based path escapes rejected at file creation** — `crates/turbomcp-cli/src/path_security.rs`. The CLI's write path now canonicalizes each ancestor of a target before creating a file, so a symlink planted inside an allowed root that points outside it is caught instead of being followed. Pre-3.1.1 only the final component was checked, leaving a TOCTOU-adjacent escape for CLI-driven writes.

### Types / Context

- **`turbomcp-types` is now the sole canonical home for MCP types** — completes the consolidation started in 3.1.0. Duplicate definitions previously living in `turbomcp-protocol` and `turbomcp-core` have been removed; downstream crates re-export from `turbomcp-types`. No behavior change for consumers using the `turbomcp` prelude.
- **`RequestContext` unified with bidirectional session state** — `crates/turbomcp-types` / `turbomcp-core`. Server-initiated requests (elicitation, sampling, roots) and inbound request handling now share one context type instead of two parallel shapes.

### Fixes

- **`StreamableHttpClientTransport` doc example handles initialization errors** — `crates/turbomcp-http/src/transport.rs`. The rustdoc example now propagates the `Result` returned by `new()` (the 3.1.0 API change) instead of `.unwrap()`-ing.
- **WASM cleanup** — `crates/turbomcp-wasm`. Removed unnecessary `.into()` calls and tightened test assertions.

### Chore

- **`MemoryTokenStore` deprecation removed** — the deprecation attribute and migration shim are gone; the store is a first-class in-memory backend again. Callers that were silencing the deprecation warning can drop the `#[allow(deprecated)]` annotations.
- **Dependency audit configuration updated** — `deny.toml` narrowed to the advisories still applicable post-3.1.0 TLS CVE fixes.
- **Clippy cleanup** across the workspace.

## [3.1.0] - 2026-04-17

This release lands the remediation pass from the v3.0.13 audit
(`.strategy/AUDIT_v3.0.13_ACTION_PLAN.md`). Five categories of fix: security
correctness, transport correctness, protocol/macro correctness, CI/test
coverage, extension-crate honesty markers.

### Security

- **`is_token_expired` is no longer a no-op** — `crates/turbomcp-auth/src/oauth2/client.rs:626`. Pre-3.1 the check `expires_in == 0` treated a relative duration as a countdown clock; it never returned `true`, so OAuth callers silently forwarded expired bearer tokens forever. `TokenInfo` now carries `issued_at: Option<SystemTime>` (serde-default for back-compat with cached v3.0 token entries), populated by `OAuth2Client::token_response_to_token_info`. New `TokenInfo::expires_at`, `is_expired`, and `is_expired_with_skew(Duration)` helpers; `is_token_expired` delegates to them with a 60s clock skew.

- **DPoP `ath` claim is now enforced at the resource server (RFC 9449 §4.3)** — `crates/turbomcp-dpop/src/proof.rs`. New public `ProofContext { TokenEndpoint, ResourceServer }` enum threaded through `validate_proof` / `parse_and_validate_jwt` (BREAKING — see Migration). At a resource server, presenting an access token alongside a proof without `ath` now returns `DpopError::AccessTokenHashFailed`. Pre-3.1 a stolen DPoP proof could be paired with a separately-issued access token, defeating sender-constraint binding. New regression test `test_resource_server_requires_ath_when_token_present`.

- **TLS certificate validation CVEs resolved** — `Cargo.lock` updates for `aws-lc-sys 0.38.0 → 0.40.0` (RUSTSEC-2026-0044, RUSTSEC-2026-0048) and `rustls-webpki 0.103.9 → 0.103.12` (RUSTSEC-2026-0049, RUSTSEC-2026-0098, RUSTSEC-2026-0099). Affected every outbound HTTPS in `turbomcp-auth` (OIDC discovery, JWKS), `turbomcp-transport`, and `turbomcp-client`. `cargo audit` now reports zero open advisories beyond the documented `paste` (compile-time-only) / `proc-macro-error` / `rand` low-impact entries.

- **`JwtValidator::new` and `MultiIssuerValidator::add_issuer` now apply SSRF protection by default** — `crates/turbomcp-auth/src/jwt/validator.rs`. Pre-3.1 these constructors performed unguarded HTTP fetches to the issuer-derived OIDC discovery URL. In multi-issuer setups where the issuer string comes from an attacker-controllable JWT payload, that was an SSRF. The default constructors now wrap an `SsrfValidator::default()` policy (blocks loopback, RFC 1918, link-local, cloud metadata). New `new_unchecked` / `add_issuer_unchecked` opt-outs for test/dev against private OIDC providers.

- **DPoP nonce tracker has a bounded capacity and inline cleanup** — `crates/turbomcp-dpop/src/proof.rs`. `MemoryNonceTracker` now supports `with_capacity(usize)` (default 1,000,000) with time-ordered eviction triggered at 80% high-water inside `track_nonce`. Pre-3.1 the map was unbounded with no automatic cleanup, and `is_nonce_used` did an O(n) constant-time scan — both compound CPU+memory DoS vectors via unique-JTI flooding. The lookup is now O(1) hashed (server-generated nonces have no per-character secret to leak through hashmap timing).

- **OAuth redirect URI no longer accepts `0.0.0.0`** — `crates/turbomcp-auth/src/oauth2/client.rs` and `crates/turbomcp-auth/src/oauth2/resource.rs`. `0.0.0.0` is the bind-all unspecified address, not loopback, so a callback sent to it can be intercepted by any process on any interface (RFC 8252 §7.3 violation). Allowed loopback hosts are now exactly `127.0.0.1`, `[::1]`, and `localhost`.

- **API keys are no longer stored plaintext in memory** — `crates/turbomcp-auth/src/providers/api_key.rs`. `ApiKeyProvider` now stores BLAKE3 digests as the map key; plaintext values are dropped at the end of `add_api_key` and never retained. Lookup is O(1) over digests with constant-time hashing of the input. `add_api_key` now returns `McpResult<()>` and rejects keys shorter than `MIN_API_KEY_LENGTH` at insertion. `list_api_keys` removed (digests can't be inverted to plaintext); replaced by `api_key_count()`.

- **PKCE verifier returned as `secrecy::SecretString`** — `crates/turbomcp-auth/src/oauth2/client.rs:425`. `authorization_code_flow` now returns `(String, SecretString)` instead of `(String, String)` so the verifier zeroes on drop and won't leak through `Debug` / log accidentally. (BREAKING — see Migration.)

- **OAuth `state` validation no longer leaks length through timing** — `crates/turbomcp-auth/src/oauth2/validation.rs`. `validate_oauth_state` now compares fixed-length SHA-256 digests with `subtle::ConstantTimeEq`. Pre-3.1 raw strings were compared, and `ct_eq` short-circuits on length mismatch — a small length oracle.

### Transport

- **HTTP server has graceful shutdown** — `crates/turbomcp-server/src/transport/http.rs`. New `run_with_shutdown(handler, addr, config, graceful_shutdown)` entry point; `axum::serve(...).with_graceful_shutdown(shutdown_signal(...))` waits for SIGINT and, on Unix, SIGTERM, then drains in-flight requests up to the configured timeout (max 60s). `ServerBuilder::with_graceful_shutdown(Duration)` is now actually wired through; pre-3.1 it was a stored-but-ignored knob and SIGTERM aborted in-flight responses.

- **HTTP client constructor returns `Result` instead of panicking** — `crates/turbomcp-http/src/transport.rs:303`. `StreamableHttpClientTransport::new` now returns `TransportResult<Self>`, propagating the underlying `reqwest::Client::build()` failure. (BREAKING — see Migration.) Pre-3.1 a bad TLS configuration (e.g., a malformed custom CA cert byte slice) would panic the calling process.

- **HTTP endpoint discovery synchronizes via `oneshot` instead of a 500 ms `sleep`** — `crates/turbomcp-http/src/transport.rs`. `connect()` now awaits an `endpoint_ready` oneshot fired by the SSE task on the first `endpoint` event, with a timeout bounded by `config.timeout`. Pre-3.1 a fixed 500 ms wait raced on slow networks / cold caches and the first `send()` could be routed to a stale endpoint.

- **WebSocket outbound channels are bounded (DoS fix)** — `crates/turbomcp-transport/src/axum/handlers/websocket.rs`, `axum/websocket_factory.rs`. New `WS_OUTBOUND_CAPACITY = 1024` constant; both handler paths use `mpsc::channel(...)` instead of `mpsc::unbounded_channel()`. A slow / hostile client can no longer drive the server out of memory by reading slower than messages arrive. The bidirectional dispatcher (`websocket_bidirectional.rs::WebSocketDispatcher`) takes a bounded `Sender` and `await`s `send`. Pong replies use `try_send` so a saturated buffer closes the connection rather than stalling the receive loop.

- **STDIO no longer silently drops messages under backpressure** — `crates/turbomcp-stdio/src/transport.rs:476`. The reader task now `send().await`s on the bounded message channel rather than `try_send`-and-drop-on-full. Pre-3.1 a slow consumer caused silent message loss with only a `warn!` log; request/response correlation broke under load.

- **TCP connections set `TCP_NODELAY` after accept and connect** — `crates/turbomcp-tcp/src/transport.rs`. MCP messages are typically small and latency-sensitive; without disabling Nagle, each frame could wait up to 200 ms for coalescing.

- **HTTP client exposes async `recv_async()`** — `crates/turbomcp-http/src/transport.rs`. New inherent method that awaits on both the POST response queue and the SSE stream via `tokio::select!` (biased toward responses). Complements `Transport::receive`, which is non-blocking by contract; `receive` docs now call this out explicitly so client code picks the right primitive.

- **SSE chunk reads are timeout-guarded** — `crates/turbomcp-http/src/transport.rs`. `StreamableHttpClientConfig::sse_read_timeout` (default 5 minutes) wraps each `stream.next()` in `tokio::time::timeout` so a silent TCP half-open breaks the SSE task and lets the reconnect loop take over instead of stalling forever.

### Protocol

- **`ProtocolConfig::default()` is now multi-version** — `crates/turbomcp-server/src/config.rs`. The default `supported_versions` is now `ProtocolVersion::STABLE.to_vec()` instead of `[LATEST]`. Older clients (e.g. on 2025-06-18) are accepted and routed through the existing `VersionAdapter` infrastructure. Use `ProtocolConfig::strict(version)` to restore exact-match behavior. Pre-3.1 the default rejected every client not on the latest spec, even though the adapters existed.

- **JSON-RPC error code range validated** — `crates/turbomcp-protocol/src/jsonrpc.rs`. `JsonRpcError::new` now logs a `tracing::warn!` for codes outside the JSON-RPC 2.0 server-error range (`-32099..=-32000`) and the standardized codes (`-32700, -32600, -32601, -32602, -32603`). New `JsonRpcError::with_validated_code` constructor returns `Err` for out-of-range codes. Pre-3.1 any `i32` was silently accepted, risking collision with future spec assignments.

- **`URLElicitationRequiredError` type added** — `crates/turbomcp-protocol/src/types/elicitation.rs`. Carries `url`, `description`, `elicitation_id` and a constant `ERROR_CODE = -32001`. Servers that need URL-mode elicitation but receive a form-mode request can now signal it spec-conformantly.

- **`ResourceTemplate::new(name, uri_template)` validates RFC 6570 structure at construction** — `crates/turbomcp-protocol/src/types/resources.rs`. New `validate_uri_template` helper rejects unbalanced braces and nested `{...}`. The public `uri_template` field stays writable so wire-format deserialization still round-trips, but server-side construction now catches typos at build-time.

- **`VersionManager::with_default_versions()` no longer hides an `unwrap()`** — `crates/turbomcp-protocol/src/versioning.rs:235`. Replaced with an `expect("known_versions is non-empty by const construction")` that names the contract.

- **`CompositeHandler` prefix matching no longer mis-splits prefixes containing `_` or `://`** — `crates/turbomcp-server/src/composite.rs`. `parse_prefixed_tool` / `parse_prefixed_uri` / `parse_prefixed_prompt` now look up the matching mounted prefix (longest-first) instead of `split_once('_')`. Pre-3.1 a prefix like `my_weather` mounted with tool `get_forecast` would fail to route because the joined name `my_weather_get_forecast` split as `("my", "weather_get_forecast")`.

- **`CompositeHandler::mount` vs `try_mount` clarified** — `crates/turbomcp-server/src/composite.rs`. Rustdoc now steers new code at `try_mount` (returns `Result` on duplicate prefix) and flags `mount` as a candidate for v4 deprecation, while keeping it ergonomic for static setups (tests, examples, small servers with compile-time-known prefix sets).

### Macros

- **`#[tool]` schema fallback no longer collapses scalar parameter types to `{"type":"object"}`** — `crates/turbomcp-macros/src/tool.rs:384`. When `schemars::schema_for!` emits a non-object root schema (e.g., `{"type":"boolean"}` for `bool`, `{"anyOf":[..., {"type":"null"}]}` for `Option<T>`), the fragment is now wrapped under `allOf` so it correctly describes the property instead of being silently replaced by a generic object schema. Pre-3.1, scalar-typed parameters appeared as opaque `object`s in the tool input schema, and LLM clients sent wrong-typed values.

- **`#[tool]` optional-parameter parsing distinguishes "absent" from "present-but-malformed"** — `crates/turbomcp-macros/src/tool.rs:496`. The previous `.transpose().map_err(...)?.flatten()` chain mishandled the `Option<Option<T>>` shape. Replaced with explicit `match args.get(name)`.

- **`#[prompt]` arguments now surface `#[description("...")]`** — `crates/turbomcp-macros/src/server.rs`. Parameter descriptions are pulled from the `#[description]` attribute (mirroring the `#[tool]` extraction) and emitted into `PromptArgument.description`. Pre-3.1 prompts always emitted `description: None`.

### CI / Tests / Observability

- **Integration tests now run in CI** — `.github/workflows/test.yml`. New `Integration tests` and `Doc tests` steps run `cargo test --workspace --all-features --tests` and `--doc` alongside the existing `--lib --bins`. Pre-3.1 ~600 integration / compliance / fault-injection tests in `tests/` and per-crate `tests/` were never executed in CI.

- **MSRV (1.89.0) verified in CI** — new `msrv` job using `dtolnay/rust-toolchain@1.89.0` runs `cargo check --workspace --all-features`. Catches use of post-1.89 features that would break downstream consumers pinned to the declared MSRV.

- **Phantom-API tests removed** — deleted `tests/coverage_tests.rs` and `tests/external_dependency_integration.rs`. Both referenced types and methods (`StateManager`, `TransportType`, `ErrorKind::Transport`, `ctx.info()`, `into_mcp_router()`, `get_tools_metadata()`) that no longer exist in the v3 API. Once `--tests` runs in CI they would fail to compile; equivalent coverage is in the current MCP compliance suites.

- **Telemetry has a behavioral test** — new `crates/turbomcp-telemetry/tests/behavioral.rs`. Drives `TelemetryService::call` end-to-end through a tower service stack and asserts that an `mcp.request` span fires with the expected `mcp.method` field. Pre-3.1 the only telemetry tests asserted on the constant strings used as field names — they passed even when no spans were ever recorded.

- **`OriginConfig` default documented as dev-only** — `crates/turbomcp-transport/src/security/origin.rs`. `Default` returns `allow_localhost: true` for development convenience; the doc comments now state explicitly that production deployments must override this.

- **Fuzz workflow re-enabled** — `.github/workflows/fuzz.yml`. All four fuzz targets (`fuzz_jsonrpc_parsing`, `fuzz_tool_deserialization`, `fuzz_message_validation`, `fuzz_capability_parsing`) verified to compile against current types. Workflow runs on `turbomcp-protocol`-touching PRs (60 s per target) and nightly at 03:00 UTC (600 s per target), with corpus caching and crash artifact upload. Pre-3.1 the workflow was fully commented out because the targets had drifted.

- **WASM macros have a `trybuild` compile-fail harness** — `crates/turbomcp-wasm-macros/tests/`. New `trybuild` dev-dependency plus compile-fail snapshots for `#[server]` placed on non-impl syntactic shapes. Gives the crate a test harness that downstream integration tests can extend without requiring a full `turbomcp-wasm` dependency closure.

### Extension Crates

- **OpenAPI `$ref` references are resolved and inlined** — `crates/turbomcp-openapi/src/provider.rs`. `schema_to_json` now walks the converted schema and recursively expands `#/components/schemas/*` pointers into the emitted MCP tool / resource input schemas, with cycle detection that preserves the innermost `$ref` so self-referential schemas stay finite. `allOf`, `oneOf`, `anyOf`, `discriminator`, and `nullable` round-trip through the serialization path as JSON Schema keywords that MCP clients speaking JSON Schema 2020-12 consume directly. README's former "Known Limitations" section is replaced with a positive description of what's supported. New tests: `test_ref_resolution_inlines_components`, `test_ref_resolution_handles_cycles`.

- **Proxy `graphql` feature removed from `adapters` bundle** — `crates/turbomcp-proxy/Cargo.toml`. The `graphql` adapter was Phase 6 scaffolding with no `async-graphql` deps actually pinned; enabling the feature did not produce a working GraphQL adapter. Kept as a placeholder feature flag (so existing references don't break) but no longer included in `features = ["adapters"]` or `["full"]`.

- **WASM WASI completeness clarified** — `crates/turbomcp-wasm/README.md`. New section noting WASI bindings cover stdio + HTTP only (no streaming, no WASI sockets), and that the browser target is the more mature one.

### Breaking changes

See `MIGRATION.md` for `3.0.x → 3.1.0` upgrade notes. Summary:

- `TokenInfo` gains `issued_at: Option<SystemTime>` (serde default; on-disk back-compat preserved).
- `DpopProofGenerator::validate_proof` and `parse_and_validate_jwt` take a new `ProofContext` parameter.
- `StreamableHttpClientTransport::new` returns `TransportResult<Self>` instead of `Self`.
- `OAuth2Client::authorization_code_flow` returns `(String, secrecy::SecretString)` instead of `(String, String)`.
- `ApiKeyProvider::add_api_key` returns `McpResult<()>` and enforces `MIN_API_KEY_LENGTH` at insert time. `ApiKeyProvider::list_api_keys` removed (no plaintext available); use `api_key_count()`.
- `JwtValidator::new` / `MultiIssuerValidator::add_issuer` now apply a default SSRF policy. Use `new_unchecked` / `add_issuer_unchecked` for test/dev against private OIDC providers.
- `ProtocolConfig::default()` is now multi-version. Use `ProtocolConfig::strict(LATEST)` to restore the v3.0 single-version default.
- OAuth loopback redirect URIs no longer accept `0.0.0.0`. Use `127.0.0.1`, `[::1]`, or `localhost`.

## [3.0.14] - 2026-04-15

### Fixed

- **Custom URI schemes now reach registered resource handlers** — `crates/turbomcp-core/src/security.rs` previously enforced a hardcoded allowlist `["file", "http", "https", "data", "mcp"]` via `validate_uri_scheme`, and the `#[server]` macro injected that check into every generated `read_resource` before dispatch. This violated the MCP 2025-11-25 spec (`server/resources.mdx`): "The protocol defines several standard URI schemes. This list is not exhaustive — implementations are always free to use additional, custom URI schemes." In practice the allowlist silently rejected legitimate custom schemes like `apple-doc://`, `notion://`, and `slack://` before they ever reached the user's `#[resource("...")]` handler. Replaced with a narrow denylist: new `DANGEROUS_URI_SCHEMES = ["javascript", "vbscript"]` constant and `check_uri_scheme_safety` function in `turbomcp-core` (case-insensitive per RFC 3986 §3.1, returns the normalized scheme), wired through `crates/turbomcp-macros/src/server.rs` at the `read_resource` dispatch site. `InputValidationError::InvalidUriScheme` is renamed to `DangerousUriScheme`, and the public re-exports in `turbomcp-core/src/lib.rs` now expose `DANGEROUS_URI_SCHEMES` + `check_uri_scheme_safety` in place of the removed `ALLOWED_URI_SCHEMES` + `validate_uri_scheme`. SSRF protection for URIs the SDK itself dereferences remains enforced by `turbomcp-proxy`'s per-deployment scheme config, and `turbomcp-protocol`'s icon-URI check (separate MCP spec requirement mandating `https:` / `data:` only) is untouched. New regression tests in `crates/turbomcp-core/src/security.rs` cover acceptance of `apple-doc://`, `notion://`, `slack://`, `weather://`, and `custom+scheme://`, plus denylist + case-insensitive rejection of `JavaScript:` / `VBScript:`. New end-to-end tests in `crates/turbomcp/tests/v3_audit.rs` (`custom_uri_schemes_reach_registered_handlers`, `dangerous_uri_schemes_are_still_rejected`) exercise a `#[server]` with `#[resource("apple-doc://{topic}")]` and `#[resource("notion://{page}")]` handlers through the macro-generated dispatch path.

## [3.0.13] - 2026-04-14

### Added

- **MCP 2025-11-25 streamable HTTP transport, full lifecycle** — `crates/turbomcp-server/src/transport/http.rs` now implements the complete spec shape: `POST /` + `POST /mcp` for JSON-RPC requests, `GET /` + `GET /mcp` + `GET /sse` for Server-Sent Events, and `DELETE /` + `DELETE /mcp` for explicit session termination. `handle_json_rpc` emits `202 Accepted` for client JSON-RPC responses and notifications per §4, validates the `MCP-Protocol-Version` header against the per-session negotiated version, rejects `initialize` requests that already carry a session id with `400`, and returns `404` for terminated sessions. A new `build_router()` helper backs both the standalone `http::run{,_with_config}` entry points and `ServerBuilder::into_axum_router` / `into_service`, so BYO-Axum deployments pick up the same spec coverage.

- **JSON Schema draft-2020-12 support in `ToolInputSchema` / `ToolOutputSchema`** — Across `turbomcp-types`, `turbomcp-core`, and `turbomcp-protocol`, `schema_type` is now `Option<Value>` (accepts `"object"` or `["object", "null"]`), `additional_properties` is now `Option<Value>` (accepts `false` or a sub-schema like `{"type": "string"}`), and a new `#[serde(flatten)] extra_keywords: HashMap<String, Value>` field preserves arbitrary JSON Schema keywords (`oneOf`, `$schema`, `$defs`, `description`, ...) losslessly through round-trip. Covered by `test_tool_schema_preserves_arbitrary_json_schema_keywords`. Macros (`turbomcp-macros/src/tool.rs`), `turbomcp-openapi` handler, `turbomcp-wasm` registrations, `turbomcp-server/examples/manual_server.rs`, and `turbomcp-protocol` test helpers all updated to the new shape.

- **HTTP origin validation** — New `OriginValidationConfig` struct on `turbomcp-server::config` with `allowed_origins: HashSet<String>`, `allow_localhost: bool` (default `true`), and `allow_any: bool` (default `false`). Exposed on `ServerConfigBuilder` (`origin_validation`, `allow_origin`, `allow_origins`, `allow_localhost_origins`, `allow_any_origin`) and on `ServerBuilder` (`with_origin_validation`, `with_allowed_origin`, `allow_localhost_origins`, `allow_any_origin`). The HTTP transport threads the config into every POST / GET / DELETE handler via `validate_origin`, which also extracts the client IP from `ConnectInfo` or forwarded headers. Covers the MCP "Servers MUST validate the Origin header" DNS-rebinding mitigation.

- **Request ID deduplication per session** — New shared `InitializedSessionState` in `turbomcp-server/src/transport/mod.rs` tracks `seen_request_ids: HashSet<String>`, enforcing the MCP spec requirement that "The request ID MUST NOT have been previously used by the requestor within the same session." HTTP, channel, line (stdio/tcp/unix), and WebSocket transports all wire duplicate requests to a `-32600 Invalid Request` error. Notifications (id=None) bypass the dedup check.

- **Channel transport initialization lifecycle** — `turbomcp-server/src/transport/channel.rs` now enforces the same `SessionState` / `InitializedSessionState` lifecycle already present in line and WebSocket transports: rejects non-lifecycle requests before `initialize`, rejects duplicate `initialize`, and routes post-init requests through `route_request_versioned` with the negotiated `ProtocolVersion`.

- **SSE primer event for resumability** — `handle_sse` now yields an initial `Event::default().id("<session>-0").data("")` before draining the per-subscriber channel, satisfying the MCP spec's "server SHOULD immediately send an SSE event consisting of an event ID and an empty data field in order to prime the client to reconnect (using that event ID as Last-Event-ID)."

- **`RESERVED_METHOD_NAME` validation error** — `ProtocolValidator::validate_request` and `validate_notification` now emit the dedicated `RESERVED_METHOD_NAME` error code for methods starting with `rpc.`, per JSON-RPC 2.0 §6 ("Method names that begin with the word rpc followed by a period character are reserved for rpc-internal methods and extensions"). Both request and notification paths covered by new tests.

- **Comprehensive HTTP spec-compliance integration tests** — New `crates/turbomcp-server/tests/http_transport_spec.rs` covers session-id handshake, `notifications/initialized` → `202`, client JSON-RPC response POST → `202`, GET/DELETE session termination on the same endpoint, untrusted origin rejection, configured origin allowance, duplicate request-id rejection, `413 Payload Too Large` for oversized bodies (raw-TCP test, race-free), and SSE primer event emission. Nine tests, all green.

- **Channel transport duplicate request-id and silent-notification tests** (`test_channel_transport_rejects_duplicate_request_ids`, `test_channel_transport_silent_on_notification_before_init`) plus line transport silent-notification test (`test_line_transport_silent_on_notification_before_init`).

### Changed

- **`SessionManager` routes SSE messages to a single subscriber per session** — Previously backed by `tokio::sync::broadcast`, which delivered every outbound message to every active subscriber for a session. That violated MCP Streamable HTTP §Multiple Connections ("The server MUST send each of its JSON-RPC messages on only one of the connected streams; that is, it MUST NOT broadcast the same message across multiple streams"). `SessionData` now carries `subscribers: Vec<mpsc::UnboundedSender<String>>`, and `send_to_session` / `broadcast` route each message to exactly one live subscriber per session, dropping dead senders as they go. `subscribe_session` returns a dedicated `mpsc::UnboundedReceiver<String>`. Verified by the new `send_to_session_routes_to_single_subscriber` unit test.

- **`ServerBuilder::into_axum_router` / `into_service` delegate to `transport::http::build_router`** — Removed 180+ lines of duplicated `handle_json_rpc` logic from `crates/turbomcp-server/src/builder.rs`. BYO-Axum integrations now automatically inherit the full streamable HTTP spec coverage (session management, origin validation, request-id dedup, 413/413 body limits, SSE primer) rather than running a reduced fork.

- **Protocol method-name regex relaxed** — From `^[a-zA-Z][a-zA-Z0-9_/]*$` to `^[^\s\x00-\x1F]+$`, matching MCP's "just a string" rule and allowing extension-friendly names like `namespace.v1/tool-name`. The dedicated `RESERVED_METHOD_NAME` check still catches `rpc.*`.

- **HTTP client treats `405 Method Not Allowed` on GET `/sse` as "no standalone SSE"** — `crates/turbomcp-http/src/transport.rs` SSE connection task now logs and breaks its reconnection loop when the server replies 405, matching MCP spec-compliant servers that do not offer a standalone SSE stream.

- **Oversized HTTP bodies return `413 Payload Too Large`** — `build_router` now adds a `tower_http::limit::RequestBodyLimitLayer` at the middleware layer, and `handle_json_rpc` also performs an early Content-Length check and inspects the `to_bytes` error chain for `http_body_util::LengthLimitError` as a fallback. Previously mapped to `400 Bad Request`.

### Fixed

- **JSON-RPC 2.0 §4.1: transports no longer respond to notifications with errors** — Line (stdio/tcp/unix), channel, and WebSocket transports previously emitted a JSON-RPC error back to the peer when a notification was rejected (uninitialized session, duplicate request id, ...). Per spec, "Notifications are not confirmable by definition, since they do not have a Response object to be returned." The rejection paths now gate on `request.id.is_some()` for line and channel transports and use `JsonRpcOutgoing::notification_ack()` (dropped by `should_send`) for WebSocket, leaving the wire silent for notifications.

- **`turbomcp-wasm wasm_server/server.rs` compile failure under `--features wasm-server`** — Two `Tool` registrations in `tool()` / `tool_with_ctx()` initialized `extra_keywords: std::collections::HashMap::new()`, but the underlying `turbomcp-core::types::tools::ToolInputSchema::extra_keywords` field is typed `hashbrown::HashMap<String, Value>` (because the crate is `no_std + alloc`). Replaced with `HashMap::new()` so the already-imported `hashbrown` alias applies. Caught by `cargo check --workspace --all-features`.

- **`turbomcp-proxy::proxy::backend::convert_tools` compile failure** — The introspection `ToolSpec`'s `ToolInputSchema` carries a plain `schema_type: String` and flattened `additional: HashMap<String, Value>`, while `turbomcp-protocol::types::tools::ToolInputSchema` migrated to `Option<Value>` for both `schema_type` and `additional_properties`. `convert_tools` now extracts the schema-type string with an `"object"` fallback, copies `additional_properties` straight into `additional`, and propagates `extra_keywords` so arbitrary JSON Schema keywords survive proxy introspection.

## [3.0.12] - 2026-04-13

### Added

- **Draft `extensions` capability** — Both `ClientCapabilities` and `ServerCapabilities` now carry an optional `extensions: HashMap<String, Value>` map for opt-in key/value capability settings, available across `turbomcp-types`, `turbomcp-core`, and `turbomcp-protocol`. New builder helpers (`with_extensions`, `add_extension`) plus a `completions` server capability round out the stable 2025-11-25 shape. `CapabilityMatcher` treats extensions as mutually opt-in: negotiation requires both sides to declare an extension and silently disables mismatches rather than failing the session.

- **Handler-driven `initialize` response** — New `McpHandler::server_capabilities()` trait method with a default that derives tools/resources/prompts from existing listings, letting handlers override to advertise tasks, logging, completions, or draft extensions without forking the router. `build_initialize_result` now serializes the handler's full `ServerCapabilities` and `ServerInfo` via `serde_json::to_value`, so `description`, `title`, `websiteUrl`, and `icons` survive the initialize response instead of being silently dropped.

- **`Client::initialize_with_request()`** — New entry point that accepts a caller-built `InitializeRequest`, giving applications a stable way to opt into draft protocol versions or explicit capability shapes. The ergonomic `Client::initialize()` default path and auto-connect logic now share the same implementation.

- **`RequiredCapabilities` / `ClientCapabilities` extensions field** (`turbomcp-server::config`) — New `extensions: HashSet<String>` field with builder, validation, and `from_params` parsing, letting deployments require specific draft extensions from clients.

- **MCP 2025-11-25 icons plural migration in `turbomcp-core`** (SEP-973) — Replaces `icon: Option<Icon>` with `icons: Option<Vec<Icon>>` on `Implementation`, `Tool`, `Resource`, `ResourceTemplate`, and `Prompt`. Adds `description` and `website_url` to `Implementation` with builder helpers. `turbomcp-types` and `turbomcp-protocol` already carried the plural shape; this catches `turbomcp-core`'s parallel types and every literal constructor across `turbomcp-grpc` and `turbomcp-wasm` up to the spec.

- **gRPC capability + metadata parity** — `mcp.proto` gains `EmptyCapability`, elicitation, client/server task capability trees, `CompletionCapability`, and `ExtensionsCapabilities` messages, wired into `ClientCapabilities` and `ServerCapabilities`. `repeated Icon icons` replaces singular `icon` on `Implementation`, `Tool`, `Resource`, `ResourceTemplate`, and `Prompt`, with new `title`, `description`, `website_url`, and `size` fields per spec. `convert.rs` bidirectional conversions preserve extensions, elicitation, tasks, completions, and experimental capabilities via new `encode_json_map` / `decode_json_map` / `empty_capability_from_map` helpers, covered by round-trip tests for `Implementation` metadata and extensions + task tools.

### Changed

- **Version adapters strip draft `extensions`** — `V2025_11_25Adapter` and `V2025_06_18Adapter` now strip the draft `extensions` field from `filter_capabilities` and from `initialize` results; `DraftAdapter` passes it through. Regression tests cover both stripping and draft passthrough.

### Fixed

- **`wasm-server` feature compiles again** — The `wasm-server`-gated files `turbomcp-wasm/src/wasm_server/server.rs` and `composite.rs` carried two latent build breaks introduced during the icons + extensions work (they are skipped by default `cargo check --workspace --all-targets`). Removes spurious `website_url: None` from eight `Tool`/`Resource`/`ResourceTemplate`/`Prompt` literals (only `Implementation` carries `website_url`), and adds `completions: None` + `extensions: None` to the two `ServerCapabilities` constructors to match the new core shape. Verified with `cargo check`, `cargo clippy -- -D warnings`, and `cargo test --lib -p turbomcp-wasm --features wasm-server` (119 tests passing).

- **Stdio backend spawn tests no longer depend on Python** (`turbomcp-proxy`) — Tests hardcoded `python server.py` / `python -c '...'`, which fail on systems where only `python3` is on `PATH` (current macOS default) and race because `python -c` exits before `wait_for_ready` can observe a running child. Replaced with `/bin/cat`, gated `#[cfg(unix)]` since Windows handles subprocess spawning differently.

- **Workspace internal dep versions unified at 3.0.11** — `turbomcp-macros`, `turbomcp-proxy`, `turbomcp-server`, and `turbomcp-telemetry` still pinned internal deps to the stale 3.0.7 version while the rest of the tree had moved on. Switched to `workspace = true` so they inherit the workspace-declared version in one place; `turbomcp`'s remaining explicit path deps (which must keep `default-features = false`) bumped to match.

## [3.0.11] - 2026-04-02

### Added

- **`RequestContext::notify_client()`** — New method on the server-side request context for sending JSON-RPC notifications to connected clients. Enables server handlers to push `notifications/tools/list_changed`, progress events, and other fire-and-forget messages over bidirectional transports (channel, WebSocket, SSE). Accepts `impl AsRef<str>` for ergonomic method names.

- **`Client::trigger_tool_list_changed()`** — Programmatically invokes the registered `ToolListChangedHandler`, returning `HandlerResult<()>` so callers can observe failures. Designed for testing and external notification integration scenarios.

- **`Client::has_tool_list_changed_handler()`** — Check whether a tool list changed handler is registered, consistent with existing `has_roots_handler()`, `has_elicitation_handler()`, etc.

- **`HandlerRegistry::has_tool_list_changed_handler()`** — Proper `has_*` predicate on the registry, avoiding unnecessary `Arc` clone through `get_*().is_some()`.

## [3.0.10] - 2026-03-26

### Fixed

- **3.0.9 publish was missing changes** — Re-publish includes all session-level version tracking, `ServerBuilder::with_protocol()`, `ProtocolConfig` prelude re-export, `stdio::run_with_config()`, `SessionState` lifecycle enforcement, and versioned routing across all transports.

## [3.0.9] - 2026-03-26

### Added

- **Session-level protocol version tracking across all transports** — Every transport (STDIO, HTTP, TCP, Unix, WebSocket) now stores the negotiated `ProtocolVersion` after a successful `initialize` handshake and routes all subsequent requests through `route_request_versioned`, applying the correct version adapter for response filtering. Previously, version-aware routing was only available at the protocol layer; transports bypassed it.

- **MCP initialization lifecycle enforcement** — `SessionState` enum (`Uninitialized` / `Initialized(ProtocolVersion)`) enforces the MCP spec requirement that `initialize` must succeed before any other method is accepted. Pre-init requests are rejected with a clear error. Duplicate `initialize` requests are rejected. Lifecycle notifications (`notifications/initialized`, `notifications/cancelled`) pass through unconditionally.

- **`ServerBuilder::with_protocol()`** — New builder method to configure protocol version negotiation (e.g., `ProtocolConfig::multi_version()`) through the high-level builder API.

- **`ProtocolConfig` re-exported from prelude** — `turbomcp::prelude::ProtocolConfig` is now available for ergonomic multi-version server setup.

- **`stdio::run_with_config()`** — New entry point for STDIO transport that accepts `ServerConfig`, enabling multi-version protocol support for STDIO-based servers.

- **3 new transport-layer tests** — `test_line_transport_ping_after_init` (verifies requests succeed after init), `test_line_transport_rejects_before_init` (verifies pre-init rejection), `test_line_transport_rejects_duplicate_init` (verifies duplicate init rejection).

### Changed

- **`adapter_for_version()` returns `&'static dyn VersionAdapter`** — Replaced `Box<dyn VersionAdapter>` with static references to zero-sized adapter instances, eliminating per-request heap allocation.

- **HTTP `SessionManager` stores per-session protocol version** — `SessionData` struct replaces bare `broadcast::Sender`, bundling the SSE channel with an optional `ProtocolVersion`. New `set_protocol_version()` / `get_protocol_version()` methods on `SessionManager`.

- **TCP and Unix transports propagate `ServerConfig`** — Per-connection `LineTransportRunner` instances now receive the server config via `with_config()`, enabling version-aware routing on connection-oriented transports.

- **BYO Axum router (`into_axum_router`) gains version tracking** — `AppState` now carries `config`, `session_manager`, and `session_versions` map. The `handle_json_rpc` handler extracts `mcp-session-id` headers and performs per-session versioned routing.

### Removed

- **CI performance benchmarks workflow** — Removed standalone `performance.yml` workflow and consolidated test infrastructure into a single `test.yml` workflow.

## [3.0.8] - 2026-03-24

### Added

- **Multi-version MCP protocol support** — TurboMCP can now negotiate and serve multiple MCP specification versions from a single server. The version adapter system transparently filters outgoing responses to match the client's negotiated protocol version.

- **`ProtocolVersion` enum** — Replaced `type ProtocolVersion = String` alias with a proper enum (`V2025_06_18`, `V2025_11_25`, `Draft`, `Unknown(String)`). Provides `Serialize`/`Deserialize` (round-trips to canonical version strings), `Ord` (by release date), `Display`, `From<&str>`, `From<String>`, `PartialEq<&str>`, `is_stable()`, `is_known()`, and `is_draft()`. Constants: `ProtocolVersion::LATEST` and `ProtocolVersion::STABLE`.

- **Version adapter layer** (`turbomcp_protocol::versioning::adapter`) — `VersionAdapter` trait with `filter_capabilities()`, `filter_result()`, `validate_method()`, and `supported_methods()`. Factory function `adapter_for_version()` returns the appropriate adapter. Three implementations:
  - `V2025_06_18Adapter` — strips icons, execution, outputSchema from tools; icons from prompts/resources; description/icons/websiteUrl from serverInfo; tasks capability; elicitation.url sub-capability; sampling.tools sub-capability. Rejects tasks/* methods.
  - `V2025_11_25Adapter` — pass-through (current stable).
  - `DraftAdapter` — pass-through (superset of 2025-11-25).

- **`route_request_versioned()`** — New server router entry point for post-initialize requests. Validates incoming methods against the negotiated version and filters outgoing responses through the version adapter. Transport layers store the negotiated version from init and call this for subsequent requests.

- **`ProtocolConfig::multi_version()`** — Opt-in constructor that accepts all stable MCP versions. The default remains strict latest-only (matching prior behavior).

- **`ElicitationCapabilities` spec compliance** — Added `form` and `url` sub-capability structs per MCP 2025-11-25 specification. Empty capabilities object (`{}`) defaults to form-only support via `supports_form()`/`supports_url()` helpers. Builder defaults to full (form + URL). `schema_validation` retained as TurboMCP extension.

- **39 new version adapter tests** — Comprehensive coverage: serde round-trips, ordering consistency, adapter filtering for every response type, method validation, elicitation backward compat, end-to-end initialize response filtering.

### Fixed

- **`Ord`/`PartialEq` inconsistency on `ProtocolVersion::Unknown`** — Two distinct `Unknown` variants were `Ord::Equal` but `PartialEq` not-equal, violating Rust's trait contract and causing undefined behavior in `BTreeMap`/`BTreeSet`/sort. `Unknown` variants now compare lexicographically by inner string.

- **`ElicitationCapabilities` missing `form`/`url` sub-fields** — The 2025-11-25 spec requires `{ "form": {}, "url": {} }` structure in elicitation capabilities. Previously only had `schema_validation`.

### Changed

- **`SUPPORTED_VERSIONS` expanded** — Now includes both `"2025-06-18"` and `"2025-11-25"` (previously only `"2025-11-25"`). The default `ProtocolConfig` still only accepts the latest version; use `ProtocolConfig::multi_version()` to accept older clients.

- **`ProtocolConfig` uses `ProtocolVersion` enum** — `preferred_version` and `supported_versions` fields are now typed `ProtocolVersion` instead of `String`. `negotiate()` returns `Option<ProtocolVersion>`.

## [3.0.7] - 2026-03-23

### Fixed

- **`#[description]` attribute not stripped from macro output** — `strip_handler_attributes` in the `#[server]` proc macro now removes `#[description("...")]` from function parameter attributes after extracting their values for JSON schema generation. Previously, these attributes survived into the compiler output, triggering the `description` proc_macro_attribute's `compile_error!` fallback. Any server using `#[description]` on tool/resource/prompt parameters would fail to compile.

## [3.0.6] - 2026-03-18

### Security

- **SSRF bypass in JWT OIDC discovery** — `JwtValidator::discover_jwks_uri` and `JwksCache::get_client_for_issuer` now accept an optional `SsrfValidator` that validates URLs before any network I/O. Previously, `reqwest::get()` was called directly on user-controlled issuer claims, allowing SSRF against internal services. New constructors `JwtValidator::new_with_ssrf()` and `JwksClient::with_ssrf_validator()` enable SSRF-protected operation. The `ssrf` module is now unconditionally available (was previously gated behind `mcp-ssrf` feature).
- **JWT audience field RFC 7519 compliance** — `StandardClaims.aud` changed from `Option<String>` to `Option<Vec<String>>` using `serde_with::OneOrMany`, correctly handling both `"aud": "single"` and `"aud": ["one", "two"]` formats per RFC 7519 §4.1.3. Previously, tokens from enterprise IdPs (Google, Azure AD, Okta) using the array format would fail deserialization.
- **JWKS response size limit** — `JwksClient::fetch_and_cache` now enforces a 64KB response body limit before JSON parsing, preventing memory exhaustion from malicious JWKS endpoints.
- **DPoP server nonce implementation** — `generate_proof_with_params` now embeds server-provided nonces as the `"nonce"` claim in DPoP proofs per RFC 9449 §8. Previously, the nonce parameter was silently discarded.
- **PKCE `plain` method removed in WASM** — `verify_pkce` in the WASM auth provider now rejects the `"plain"` method, enforcing `"S256"` per RFC 7636 §4.2.
- **Constant-time comparison hardened in WASM** — Replaced hand-rolled branchless comparison with `subtle::ConstantTimeEq` to resist LLVM optimizer constant-time assumption violations.
- **Internal error leakage in JSON-RPC responses** — Error handler now generates an opaque UUID error ID for clients and logs the full internal error server-side, preventing reconnaissance via error messages.
- **Unbounded rate limiter memory** — Added `max_tracked_ips` (default: 100,000) to `RateLimitConfig` with automatic eviction of expired entries when capacity is reached, preventing OOM under IP spoofing attacks.
- **`lz4_flex` upgraded to 0.11.6** — Fixes RUSTSEC-2026-0041 (HIGH 8.2): information leak from uninitialized memory during decompression of invalid data.
- **`quinn-proto` upgraded to 0.11.14** — Fixes RUSTSEC-2026-0037 (HIGH 8.7): denial of service in Quinn endpoints via malformed QUIC packets.
- **`lru` replaced with `moka`** — Resolves RUSTSEC-2026-0002 (unsound `IterMut`). OAuth2 token cache now uses `moka::future::Cache` (thread-safe, lock-free, with TTL support).

### Fixed

- **`no_std` compliance in `turbomcp-types`** — Added `#![cfg_attr(not(feature = "std"), no_std)]` and cfg-conditional `HashMap`/`BTreeMap` imports in `content.rs`, `results.rs`, `protocol.rs`. Changed `std::fmt` to `core::fmt` in `traits.rs` and `protocol.rs`. Layer 1 crates now correctly support `no_std + alloc`.
- **`biased` added to shutdown-critical `select!` blocks** — `tokio::select!` in the line transport main loop and client message dispatcher now uses `biased;` to ensure shutdown signals are always checked first.
- **Production `unwrap()` removed from HTTP transport** — `HeaderValue::from_str().unwrap()` on session IDs replaced with graceful fallback.
- **Mutex poisoning risk eliminated** — `std::sync::Mutex` in channel transport replaced with `parking_lot::Mutex` (never poisons).
- **Unnecessary allocation in router** — `request.params.clone().unwrap_or_default()` replaced with borrow pattern in the initialize handler.
- **Dead code cleanup** — Removed unused `detect_server_initiated_type` function. Changed unused `SessionManager` methods to `pub(crate)`.
- **Workspace dependency consistency** — `turbomcp-grpc` now uses `{ workspace = true }` for internal deps instead of inline path specifications.
- **License compliance** — Added `OpenSSL` and `Zlib` to `deny.toml` allowlist. Added advisory ignores for compile-time-only crates (`paste`, `proc-macro-error`).

### Changed

- **Fraudulent security tests replaced** — Three tests in `security_attack_scenarios.rs` that asserted on test data (not SDK behavior) were rewritten with meaningful assertions against actual crate behavior.
- **Vacuous tests fixed** — `test_dispatcher_smoke` (zero assertions) replaced with `test_bidirectional_types_compile` with real assertions. `test_oauth2_expired_authorization` (sleep with no assertion) marked `#[ignore]` with documented implementation path.
- **Trybuild test documentation** — Disabled trybuild tests now have precise reason strings and documented TODO items for v3 compile-fail scenarios.

## [3.0.5] - 2026-03-17

### Fixed

- **Cross-platform compilation in `turbomcp-proxy`** — All Unix domain socket code (`BackendTransport::Unix`, `BackendConfig::Unix`, `UnixFrontend`, `with_unix_backend()`, `UnixTransport` import, `std::path::PathBuf` import) is now gated behind `#[cfg(unix)]`. This allows `turbomcp-proxy` to compile cleanly on Windows, where Unix sockets are unavailable. Unix-specific CLI branches (`BackendType::Unix` match arms) and tests are similarly gated. The `prelude` re-export of `UnixFrontend`/`UnixFrontendConfig` is now also conditional.

## [3.0.4] - 2026-03-15

### Added

- **Progress notification handler** — New `ProgressHandler` trait and `ProgressNotification` re-export in `turbomcp-client`. The client now routes `notifications/progress` to a registered handler instead of silently dropping them. Register via `ClientBuilder::with_progress_handler()` or `Client::set_progress_handler()`.
- **Cursor-based pagination for all list operations** — `list_tools()`, `list_resources()`, `list_resource_templates()`, and `list_prompts()` now automatically follow `next_cursor` to collect all pages (capped at 1000 pages as a safety bound). New `*_paginated(cursor)` variants (`list_tools_paginated`, `list_resources_paginated`, `list_resource_templates_paginated`, `list_prompts_paginated`) expose manual pagination control with the full result type including `next_cursor`.

## [3.0.3] - 2026-03-15

### Breaking Changes

- **Strict single-version protocol policy** — TurboMCP v3 now targets MCP `2025-11-25` only. `SUPPORTED_VERSIONS` narrowed to a single entry; `ProtocolConfig::default()` sets `allow_fallback: false`; `Version::stable()` and `VersionCompatibility::CompatibleWithWarnings` removed.
- **`Uri`, `MimeType`, `Base64String` promoted to newtypes** — These were `type Alias = String`; they are now `#[serde(transparent)]` newtype structs with `Deref<Target = str>`, `From<String>`, `From<&str>`, `AsRef<str>`, `Display`, and `PartialEq<&str>` impls. Wire format is unchanged.
- **`Content` type alias removed** — Use `ContentBlock` directly. The `pub type Content = ContentBlock` alias is deleted.
- **`ClientBuilder` consolidated** — The separate `client/builder.rs` is removed; builder logic is inlined into `turbomcp-client/src/lib.rs`. Public API is unchanged.
- **API key auth now validates against configured value** — `AuthConfig::api_key(header)` without `api_key_value` returns HTTP 500 (fail-closed). Use `with_api_key_auth_value(header, value)` or set `TURBOMCP_API_KEY_VALUE` env var.

### Security

- **Constant-time API key comparison** — API key validation now uses `subtle::ConstantTimeEq` to prevent timing side-channel attacks.
- **JWT scope enforcement** — Auth middleware validates `required_scopes` against token `scope`/`scp` claims.
- **JWT audience validation** — Validates `aud` claim against `server_uri` per RFC 8707 to prevent cross-service token reuse.
- **SSRF hardening with DNS resolution** — Proxy URL validation now resolves hostnames via `tokio::net::lookup_host` and validates all resolved IPs against private/loopback/metadata ranges.
- **JWKS URI construction fixed** — Uses `Url::join()` instead of string concatenation to avoid double-slash bugs with trailing-slash issuers.
- **Bearer token log truncation** — Revocation log now emits only an 8-character token prefix instead of the full token.

### Fixed

- **Response waiter memory leak** — `ProtocolClient` now cleans up response waiters on send failure and timeout, preventing `DashMap` entry leaks.
- **Spurious shutdown warnings** — `Client::Drop` no longer warns when `shutdown()` was already called.
- **Resilience settings silently ignored** — `ClientBuilder::build()` now returns an error (and `build_sync()` panics) if resilience settings are configured but `build_resilient()` is not used.
- **`--all-features` compilation** — Fixed missing `dpop_config` field in auth tests and `Uri` type mismatch in WASM crate.

### Changed

- **Dead code removal** — Deleted `axum_integration.rs` (1847 lines, never imported).
- **WebSocket long-running tests implemented** — Three previously-stub `#[ignore]` tests now use a real `WebSocketTestServer` harness.
- **Token lifecycle tests implemented** — Refresh token rotation and revocation tests now use real `OAuth2Client` instead of raw HTTP.

## [3.0.2] - 2026-03-08

### Changed

- **Eliminated unsafe code in `LockFreeStack`** - Replaced hand-rolled Treiber stack (using `crossbeam::epoch` raw pointers, `ptr::read`, `defer_destroy`) with safe `crossbeam::queue::SegQueue`-backed implementation. Zero unsafe blocks remain in application-level code.
- **Fixed `turbomcp-wire` compilation with `--all-features`** - Added missing `#[cfg(feature = "std")]` gate on `tracing::warn!` call in `StreamingJsonDecoder::feed()`.
- **Dependency updates** - Updated all workspace dependencies to latest versions for security, performance, and correctness:
  - **Major bumps**: `simd-json` 0.13→0.17, `jsonschema` 0.17→0.44, `config` 0.14→0.15, `flume` 0.11→0.12
  - **Runtime**: `tokio` 1.49→1.50, `hyper` 1.0→1.8, `reqwest` 0.13→0.13.2, `serde` 1.0→1.0.228, `serde_json` 1.0→1.0.149
  - **Observability**: `tracing` 0.1→0.1.44, `tracing-opentelemetry` 0.32→0.32.1, `metrics` 0.24→0.24.3
  - **Security**: `ring` 0.17→0.17.14, `jsonwebtoken` 10.2→10.3, `base64` 0.22→0.22.1
  - **Diagnostics**: `miette` 7.0→7.6, `anyhow` 1.0→1.0.102, `color-eyre` 0.6→0.6.5
  - **Testing**: `criterion` 0.8.1→0.8.2, `proptest` 1.9→1.10, `insta` 1.34→1.46, `testcontainers` 0.25→0.27, `wiremock` 0.6→0.6.5, `serial_test` 3.0→3.4
  - **Utilities**: `arc-swap` 1.6→1.8, `crossbeam` 0.8→0.8.4, `ahash` 0.8→0.8.12, `walkdir` 2.4→2.5

## [3.0.1] - 2026-03-05

### Added

- **In-process channel transport** - Zero-overhead `channel` transport using `tokio::sync::mpsc` channels for same-process MCP communication. Eliminates line framing, flushing, and redundant JSON parsing. 1.4x faster than rmcp on tool call latency (14μs vs 19μs), 1.2x higher throughput (71k rps vs 59k rps).
- **`TransportType::Channel` variant** - Added `Channel` to both `turbomcp-core` and `turbomcp-transport-traits` `TransportType` enums, with `is_local()` classification and proper `Display`/serde support.
- **`RequestContext::channel()` factory** - Convenience constructor for channel transport contexts in `turbomcp-server`.
- **`channel` feature flag** - New feature on `turbomcp-server` and `turbomcp` crates, included in `all-transports` bundle.

### Fixed

- **Channel transport type identification** - `ChannelTransport::transport_type()` now correctly returns `TransportType::Channel` instead of `TransportType::Stdio`.

## [3.0.0] - 2026-03-03

### Added

- **Telemetry Integration in top-level crate** - Integrated `turbomcp-telemetry` into the main `turbomcp` crate for instant observability.
- **New `telemetry` feature** - Added a dedicated feature flag to `turbomcp` that enables OpenTelemetry, Prometheus metrics, and structured logging.
- **Enhanced Prelude** - Added `TelemetryConfig`, `TelemetryConfigBuilder`, and `TelemetryGuard` to the `turbomcp::prelude` for improved DX.
- **Telemetry in Bundles** - Included `telemetry` in the `full` and `full-stack` feature bundles.

### Changed

- **Version Bump** - Final release version `v3.0.0` across all workspace crates.
- **Audit Completion** - Successfully completed a comprehensive "Google-grade" technical audit of the entire SDK, ensuring SOTA (Q1 2026) compliance and architectural integrity.

### Fixed

- **Example fixes** - Resolved compilation errors in `tcp_client` and `unix_client` examples by adding the missing `TaskMetadata` argument to `call_tool` calls.
- **Dependency cleanup** - Refined workspace dependencies to ensure clean propagation of features.

## [3.0.0-beta.5] - 2026-02-23

### Security

- **DPoP authentication hardening** - Comprehensive DPoP (RFC 9449) implementation across turbomcp components with enhanced proof-of-possession validation, token binding, and authorization flows (`turbomcp-auth`, `turbomcp-dpop`, `turbomcp-server`)
- **WASM authentication provider** - Full OAuth 2.1 provider for WASM targets with Web Crypto API integration, secure token storage, and PKCE support (`turbomcp-wasm`)

### Added

#### WASM Server Architecture (`turbomcp-wasm`, `turbomcp-wasm-macros`)
- **Durable Objects support** - Rate limiter, session store, state store, and token store durable objects for Cloudflare Workers
- **Streaming transport** - Streamable HTTP transport for edge-native WASM servers with SSE support
- **Composite server** - Multi-server composition with namespace isolation for WASM targets
- **Rich context system** - Enhanced request context with authentication, rate limiting, and middleware state
- **Middleware stack** - Typed middleware system for WASM servers (auth, rate limiting, logging, CORS)
- **Testing utilities** - Comprehensive test harness for WASM server implementations

#### CLI Enhancements (`turbomcp-cli`)
- **`turbomcp new` command** - Project scaffolding with templates for WASM, native, and hybrid servers
- **`turbomcp build` command** - WASM-aware build pipeline with wasm-pack integration
- **`turbomcp deploy` command** - Deploy scaffolding for Cloudflare Workers and other edge platforms

#### Streamable HTTP Transport (`turbomcp-transport-streamable`)
- New crate providing MCP 2025-11-25 Streamable HTTP transport types
- Session management with configurable timeouts and cleanup
- SSE event stream handling with proper connection lifecycle

#### MCP Content Types Enhancement (`turbomcp-types`, `turbomcp-protocol`)
- **Metadata fields** - Added metadata support to MCP content types for extensibility
- **Polymorphic serialization** - Robust `SamplingContentBlock` serialization supporting text, image, and audio content
- **`Role` display implementation** - `Display` trait for `Role` enum for human-readable output

#### Auth Tower Middleware (`turbomcp-auth`)
- **Rate limiting middleware** - Token bucket rate limiter as Tower middleware with configurable per-client limits
- **Auth metrics** - Observable authentication metrics (success/failure rates, latency histograms)
- **Auth context** - Request-scoped authentication context with claims, scopes, and DPoP binding

### Changed

- **Strict protocol compliance** - Enhanced macro-generated code for stricter MCP protocol adherence across tool handlers and server initialization (`turbomcp-macros`, `turbomcp-core`)
- **Error handling improvements** - Extended `McpError` with additional error variants for protocol compliance
- **Router enhancements** - Improved handler routing with better error propagation (`turbomcp-core`)
- **Client dispatcher** - Refined client-server interaction patterns (`turbomcp-client`)

### Fixed

- **Protocol compliance** - Fixed strict protocol compliance issues in server macro generation and tool handler dispatch (`turbomcp-macros`, `turbomcp-core`)
- **Name alias resolution** - Fixed crate name alias configuration

### Internal

- Code cleanup and polish across workspace
- CI workflow improvements for WASM builds and performance testing
- Dependency version updates across all crates

## [3.0.0-beta.4] - 2026-02-17

### Security

#### Comprehensive Security Audit Remediation
Full security audit across all 25 crates with fixes at all severity levels.

#### CRITICAL (`turbomcp-auth`, `turbomcp-dpop`, `turbomcp-wasm`)
- **JWT algorithm confusion prevention** - Fail-closed validation when algorithm list is empty
- **Key-type/algorithm compatibility enforcement** - RSA keys restricted to RS* algorithms, EC keys to ES* algorithms
- **Secret redaction in serialization** - Auth config secrets now serialize as `[REDACTED]` instead of plaintext
- **DPoP proof replay protection** - Enhanced nonce validation and proof binding checks
- **WASM JWT hardening** - Replaced `window.atob()` with standard `base64` crate for universal WASM target support

#### HIGH (`turbomcp-client`, `turbomcp-transport`, `turbomcp-protocol`)
- **Client mutex upgrade** - Replaced `std::sync::Mutex` with `parking_lot::Mutex` (no panic on poisoned lock)
- **Bounded STDIO messages** - `LinesCodec::new_with_max_length()` prevents unbounded memory allocation
- **Session ID length validation** - `SessionId` rejects IDs longer than 256 bytes
- **TCP strict mode** - Configurable `strict_mode` for JSON parse error handling (disconnect vs log-and-continue)

#### MEDIUM (`turbomcp-auth`, `turbomcp-protocol`, `turbomcp-websocket`)
- **SSRF protection hardening** - Blocks private networks, localhost, cloud metadata, link-local, multicast
- **RFC 8414 OpenID Connect Discovery** - JWT validator supports async discovery of JWKS endpoints
- **DPoP binding validation** - `AuthContext::validate_dpop_binding()` for thumbprint verification
- **Enhanced elicitation validation** - Stricter input validation for elicitation request types

#### LOW (across workspace)
- **EMA overflow protection** - Saturating arithmetic in transport metrics prevents u64 overflow
- **gRPC capability validation** - `validate_capabilities()` builder method with `tracing::warn!`
- **Unix socket graceful shutdown** - Broadcast-based shutdown with `JoinSet` task lifecycle management
- **CLI path validation** - Absolute path verification before filesystem operations
- **Macro error improvements** - `syn::Error` span-based errors for better IDE integration
- **Configurable HTTP User-Agent** - Optional `user_agent` field to control fingerprinting

### Added

#### New Crates
- **`turbomcp-openapi`** - OpenAPI 3.x to MCP conversion
  - GET endpoints → MCP Resources, POST/PUT/PATCH/DELETE → MCP Tools
  - Built-in SSRF protection, configurable timeouts, regex route mapping
- **`turbomcp-transport-streamable`** - Streamable HTTP transport types (MCP 2025-11-25)
  - Pure no-I/O SSE encoding/decoding, session management, `no_std` support

#### WASM Server Architecture (`turbomcp-wasm`)
- **Durable Objects** - `DurableRateLimiter`, `DurableSessionStore`, `DurableStateStore`, `DurableTokenStore`
- **Streamable Transport** - Session-based HTTP streaming with Server-Sent Events
- **Enhanced Auth Provider** - WASM-native crypto, multi-provider OAuth 2.1, DPoP, JWKS caching
- **Rich Request Context** - HTTP headers, method, path, query, correlation IDs, auth principal
- **Middleware System** - Request/response interception, rate limiting, logging hooks
- **Visibility Control** - Tool/resource/prompt visibility with user/role-based access
- **Composite Servers** - Compose multiple servers with automatic namespacing and secure CORS

#### WASM Procedural Macros (`turbomcp-wasm-macros`)
- `#[server(name = "...", version = "...")]` - Transform impl blocks into MCP servers
- `#[tool("description")]`, `#[resource("uri")]`, `#[prompt("description")]` - Handler registration
- Identical attribute syntax to native `turbomcp-macros`

#### Server Composition (`turbomcp-server`)
- **Composite Server** - Combine multiple servers with automatic prefixing
- **Typed Middleware** - Per-operation middleware hooks for all MCP operations
- **Visibility/Access Control** - Role-based resource access

#### CLI Enhancements (`turbomcp-cli`)
- `turbomcp build` - Build for native and WASM targets (Cloudflare Workers, Deno, generic wasm32)
- `turbomcp dev` - Development server with hot reload and file watching
- `turbomcp install` - Install servers to Claude Desktop and Cursor
- `turbomcp deploy` - Deploy to Cloudflare Workers
- `turbomcp new` - Create new MCP server projects from templates

#### Child Process Support (`turbomcp-stdio`)
- `StdioTransport::from_child(&mut Child)` - Transport from spawned child process
- `StdioTransport::from_raw<R, W>(reader, writer)` - Custom `AsyncRead`/`AsyncWrite` streams

#### Custom Struct Tool Returns (`turbomcp-core`)
- `IntoToolResult` for `Json<T>` - Tool handlers can return custom structs wrapped in `Json<T>`

#### Macro Enhancements (`turbomcp-macros`)
- **Tags and versioning** - `#[tool(tags = ["admin"], version = "2.0")]` on tools, resources, prompts
- **Type-based `RequestContext` detection** - Detects by type, not parameter name
- **Improved error messages** - `syn::Error` span-based errors, better deprecated attribute guidance

#### Authentication (`turbomcp-auth`)
- `AuthContext` with `requires_dpop()` and `validate_dpop_binding()` methods
- JWT validator async creation with RFC 8414 discovery

### Changed

#### Breaking
- **JWT validator** - `JwtValidator::new()` is now async with RFC 8414 discovery
- **Error types** - `McpError::validation()` → `McpError::invalid_params()` in auth validation

#### Improvements
- **CORS hardening** - Echoes request `Origin` header instead of wildcard `*`, adds `Vary: Origin`
- **Prelude** - Added `Role` to prelude for ergonomic `PromptResult` builder API
- **`parking_lot` workspace dep** - Standardized to 0.12.5 across workspace
- **WASM builder API** - `.tool()` replaces `.with_tool()` (deprecated), same for resources/prompts

### Fixed

- **JWT base64 decoding** (`turbomcp-wasm`) - Cloudflare Workers compatibility (no `window.atob()`)
- **Property test** (`turbomcp-transport`) - `prop_cache_clear_works` deduplicates IDs correctly
- **Prompt context detection** (`turbomcp-macros`) - Detects `&RequestContext` by type, not name
- **Client semaphore handling** (`turbomcp-client`) - Graceful degradation when handler semaphore closed
- **Sampling handler** (`turbomcp-client`) - Removed panic on poisoned lock

### Documentation

- **Macro syntax** (`docs/api/macros.md`) - Corrected resource macro syntax, parameter descriptions
- **McpHandler Clone bound** (`turbomcp-core`) - Documented Arc pattern for shared state
- **Wire codec** (`turbomcp-wire`) - Send+Sync docs, MsgPackCodec security notes
- **TelemetryGuard lifecycle** (`turbomcp-telemetry`) - Drop behavior documentation
- **CLI security warnings** (`turbomcp-cli`) - STDIO risks, token exposure, permissions

### Test Results

- 1,787 tests passing
- Zero clippy warnings with `--all-features`
- All transports verified: STDIO, TCP, HTTP, WebSocket, Unix socket, gRPC

## [3.0.0-beta.3] - 2026-01-22

### Security

#### JWT Algorithm Confusion Attack Prevention (`turbomcp-wasm`)
- **Fail-Closed Algorithm Validation** - Empty algorithm lists now return an error instead of bypassing validation
- **Key-Type/Algorithm Compatibility** - RSA keys can only be used with RS* algorithms, EC keys with ES* algorithms
- **Removed `Default` for `JwtConfig`** - Prevents accidental creation of insecure configurations
- **HTTPS Enforcement for JWKS** - JWKS URLs must use HTTPS (localhost exempt for development)
- Added `allow_insecure_http()` for development/testing only
- Added comprehensive security tests for algorithm confusion and HTTPS validation

### Added

#### Worker Error Integration (`turbomcp-wasm`)
- **`WorkerError` newtype wrapper** - Enables `worker::Error` to `ToolError` conversion via `.map_err(WorkerError)`
- **`WorkerResultExt` trait** - Ergonomic `.into_tool_result()` method for `worker::Result<T>`
- Both approaches enable full `?` operator support with Cloudflare Workers APIs (KV, Durable Objects, R2, D1, etc.)

### Documentation

#### OAuth and Authentication (`turbomcp-wasm`)
- **Comprehensive OAuth Protection Guide** - Three authentication patterns documented:
  1. Cloudflare Access (recommended for production)
  2. Custom JWT Validation (for self-hosted OAuth/OIDC)
  3. Bearer Token (development only, with security warnings)
- **Worker Error Integration Examples** - Usage examples for `WorkerError` and `WorkerResultExt`
- **Security Checklist** - Production deployment checklist for authentication

## [3.0.0-beta.2] - 2026-01-20

### Documentation

#### Security & Authentication
- **DPoP ES256-Only Rationale** (`turbomcp-dpop`) - Comprehensive documentation explaining:
  - Why ES256 (ECDSA P-256) is the only supported algorithm
  - Security comparison table (ES256 vs RSA)
  - RUSTSEC-2023-0071 timing attack vulnerability reference
  - Migration guide for users transitioning from RSA-based DPoP
  - NIST SP 800-186 compliance notes

- **WASM Secret Management** (`turbomcp-wasm`) - Added best practices documentation:
  - `worker::Env` pattern for Cloudflare Workers secrets
  - Cloudflare Access authentication example with `CloudflareAccessAuthenticator`
  - Anti-patterns to avoid (hardcoded secrets)
  - `wrangler.toml` configuration examples

- **CLI Secure Credential Roadmap** (`turbomcp-cli`) - Documented planned features:
  - OS-native keychain integration (macOS Keychain, Windows DPAPI, Linux libsecret)
  - Planned `turbomcp-cli auth login/logout` commands
  - Current workarounds using `--auth` flag and environment variables

### Internal

- Security audit recommendations validated and addressed (WASM and Native Auth)
- Architecture decision records updated (ADR-001: Transport Architecture)
- Removed completed audit report files

## [3.0.0-beta.1] - 2026-01-18

### 🎉 Beta Release

TurboMCP v3.0 enters beta! This release represents a **complete architectural rewrite** with
a net reduction of 47,000+ lines of code while adding powerful new capabilities. The codebase
is now leaner, faster, and more maintainable.

**Highlights:**
- Zero-boilerplate proc macros for native AND WASM MCP servers
- Unified `McpHandler` trait works across all deployment targets
- All dependencies updated to latest versions (reqwest 0.13, tokio 1.49, axum 0.8.8)
- Comprehensive security hardening with error message sanitization

### Added

#### Zero-Boilerplate Architecture (`turbomcp-macros`)
- **Pristine V3 Macro System** - Complete rewrite of procedural macros
  ```rust
  use turbomcp::prelude::*;

  #[derive(Clone)]
  struct Calculator;

  #[mcp_server(name = "calculator", version = "1.0.0")]
  impl Calculator {
      #[tool(description = "Add two numbers")]
      async fn add(&self, a: i64, b: i64) -> i64 {
          a + b
      }
  }

  #[tokio::main]
  async fn main() {
      Calculator.run_stdio().await.unwrap();
  }
  ```
- **Automatic JSON Schema Generation** - Tool parameters derive schemas from Rust types
- **Multi-Transport Support** - Generated methods for `run_stdio()`, `run_tcp()`, `run_http()`, `run_unix()`
- **Type-Safe Tool Registration** - Compile-time validation of tool signatures

#### Core Architecture (`turbomcp-core`)
- **`McpHandler` Trait** - Unified handler interface for all deployment targets
- **`RequestContext`** - Rich context with correlation IDs, headers, transport info
- **`Router`** - JSON-RPC routing with compile-time method registration
- **`McpResult<T>` / `ToolResult`** - Ergonomic response types
- **Security Module** - Path traversal prevention, input sanitization, error message filtering

#### Server Framework (`turbomcp-server`)
- **`ServerBuilder`** - Fluent API for server construction
  ```rust
  ServerBuilder::new("my-server", "1.0.0")
      .tool("greet", "Greet someone", greet_handler)
      .resource("config://app", config_handler)
      .build()
  ```
- **Transport Modules** - New `transport::stdio`, `transport::tcp`, `transport::http` modules
- **Automatic Capability Detection** - Server capabilities derived from registered handlers

#### WASM Enhancements (`turbomcp-wasm`)
- **Portable Server Example** - Same handler code runs natively and on Cloudflare Workers
- **Updated for V3 Architecture** - Full compatibility with unified `McpHandler` trait

#### Security
- **Error Message Sanitization** - Sensitive information (paths, IPs, internal errors) filtered from client responses
- **Production-Safe Defaults** - Sanitization enabled by default, can disable for development

### Changed

#### Dependencies (Latest Versions)
- **reqwest**: 0.12 → 0.13 (with new `OAuth2HttpClient` adapter for oauth2 compatibility)
- **tokio**: 1.47 → 1.49
- **axum**: 0.8.4 → 0.8.8
- **tower**: 0.5.2 → 0.5.3
- **thiserror**: 2.0.16 → 2.0.18
- **sonic-rs**: 0.3 → 0.5
- **compact_str**: 0.8 → 0.9
- **criterion**: 0.7 → 0.8
- **opentelemetry**: 0.28 → 0.31
- **opentelemetry_sdk**: 0.28 → 0.31
- **tracing-opentelemetry**: 0.29 → 0.32
- **metrics**: 0.23 → 0.24
- **metrics-exporter-prometheus**: 0.17 → 0.18

#### OAuth2 Compatibility (`turbomcp-auth`)
- **New `OAuth2HttpClient` Adapter** - Bridges reqwest 0.13 with oauth2 5.0's `AsyncHttpClient` trait
- oauth2 5.0 internally depends on reqwest 0.12, this adapter enables the latest reqwest

#### Constants Consolidation (DRY Compliance)
- **Single Source of Truth** - All protocol constants now in `turbomcp-core`:
  - `PROTOCOL_VERSION`, `SUPPORTED_VERSIONS`
  - `error_codes::*`, `methods::*`
- **Re-exports** - Dependent crates re-export from `turbomcp-core`

### Removed

#### Legacy Code (-47,000 lines net)
- **`turbomcp-macros`**: Removed legacy V2 macro modules (attrs, helpers, template, uri_template, etc.)
- **`turbomcp-server`**: Removed old handler system, elicitation module, multi-tenant config
- **`turbomcp`**: Removed injection, lifespan, registry, session, simd, sse_server modules
- **Test Suites**: Removed 20+ legacy integration test files (replaced by V3 tests)

#### Dead Code Cleanup
- **turbomcp-types**: Removed duplicate `MCP_PROTOCOL_VERSION` constant
- **turbomcp-types**: Deleted vestigial `error.rs` file
- **turbomcp-protocol**: Deleted empty `capabilities.rs.tmp` temp file
- **turbomcp-server**: Removed local `SUPPORTED_PROTOCOL_VERSIONS` constant

### Fixed

- **reqwest 0.13 TLS Configuration** - Removed deprecated `tls_built_in_root_certs()` call (reqwest 0.13 uses rustls-platform-verifier by default)

### Documentation

- **New**: `docs/V3_ARCHITECTURE.md` - Comprehensive architecture guide
- **New**: `docs/V3_UNIFIED_ARCHITECTURE.md` - Unified design principles
- **New**: `docs/guide/wasm.md` - WASM deployment guide
- **Updated**: `docs/getting-started/quick-start.md` - V3 examples
- **Updated**: `docs/getting-started/first-server.md` - Zero-boilerplate walkthrough
- **Updated**: `docs/guide/handlers.md` - New handler patterns
- **Updated**: `docs/architecture/v3-migration.md` - Migration guide

### Internal

- Comprehensive crate-by-crate audit completed across all 23 crates
- Verified consistent versioning (3.0.0-beta.1), lint settings, and documentation
- Confirmed no vestigial or partially implemented code remains
- All workspace tests passing

## [2.3.7] - 2026-01-05

### Added
- **Protocol Compliance Tests** (`turbomcp-protocol`) - Added comprehensive MCP basic protocol compliance tests to ensure strict adherence to the specification.

### Fixed
- **WebSocket Stability** (`turbomcp-transport`) - Fixed a test hang issue by checking connection state before receiving messages, improving overall WebSocket transport reliability.
- **Protocol Capabilities** - Updated server middleware and protocol capabilities to better align with compliance requirements.

## [2.3.6] - 2026-01-03

### Security

This release includes multiple security hardening improvements identified during a comprehensive audit.

#### CRITICAL
- **TLS certificate validation bypass gate** (`turbomcp-transport`) - Disabling certificate validation now requires explicit opt-in via `TURBOMCP_ALLOW_INSECURE_TLS=1` environment variable. Without this, the client will panic with a security error. This prevents accidental deployment of insecure configurations.
- **jsonwebtoken consolidated to v10.2** - Unified all crates on `jsonwebtoken` v10.2.0 with `aws_lc_rs` crypto backend, eliminating version fragmentation and ensuring consistent security.

#### HIGH
- **TLS 1.3 default** (`turbomcp-transport`) - Default minimum TLS version changed from 1.2 to 1.3 for improved security. TLS 1.2 remains available via `TlsVersion::Tls12` but is now deprecated.
- **Enhanced path traversal protection** (`turbomcp-protocol`) - Added detection for URL-encoded patterns (`%2e`, `%252e`), null byte injection (`\0`, `%00`), and Unicode lookalike characters.
- **JWT algorithm allowlist** (`turbomcp-auth`) - `MultiIssuerValidator` now validates JWT algorithms before processing, only permitting asymmetric algorithms (ES256/384, RS256/384/512, PS256/384/512) to prevent algorithm confusion attacks.
- **Explicit rustls backend** (`turbomcp-transport`, `turbomcp-proxy`) - HTTP client now explicitly uses rustls via `.use_rustls_tls()` to prevent native-tls fallback issues with TLS 1.3.

#### MEDIUM
- **API key minimum length** (`turbomcp-auth`) - API keys must now be at least 32 characters (`MIN_API_KEY_LENGTH`). Shorter keys are rejected to prevent brute-force attacks.
- **DPoP nonce storage warnings** (`turbomcp-dpop`) - `MemoryNonceTracker` now logs security warnings about single-instance limitations in production deployments.

### Changed
- `TlsVersion::default()` now returns `Tls13` instead of `Tls12`
- `validate_api_key()` returns `false` for keys shorter than 32 characters
- `reqwest` dependency updated to use `rustls-tls` feature with default-features disabled

### Dependencies
- `jsonwebtoken`: 10.1 → 10.2 (with `aws_lc_rs` and `use_pem` features)
- `reqwest`: Added `rustls-tls` feature, disabled native-tls default
- `oauth2`: Added `rustls-tls` feature to eliminate native-tls dependency
- `tokio-tungstenite`: Switched from `native-tls` to `rustls-tls-native-roots` feature
- `criterion`: Unified all crates on v0.7.0 (workspace version)
- Removed `atty` dependency in favor of `std::io::IsTerminal` (Rust 1.70+ stdlib)
- **native-tls completely eliminated** from dependency tree (security + portability improvement)

## [2.3.5] - 2025-12-16

### Added

#### Protocol Version Configuration (`turbomcp-server`, `turbomcp-macros`)

- **Configurable MCP protocol version negotiation** - Servers can now configure which protocol
  versions they support and how version negotiation works with clients.

- **Pre-built configurations**:
  - `ProtocolVersionConfig::latest()` - Default: Prefer `2025-11-25` (latest official spec) with fallback enabled
  - `ProtocolVersionConfig::compatible()` - Prefer `2025-06-18` for Claude Code compatibility
  - `ProtocolVersionConfig::strict(version)` - Only accept the specified version, reject mismatches
  - `ProtocolVersionConfig::custom(preferred, supported)` - Full control over version negotiation

- **ServerBuilder support** (`turbomcp-server`):
  ```rust
  use turbomcp_server::{ServerBuilder, ProtocolVersionConfig};

  // Use Claude Code compatible settings
  let server = ServerBuilder::new()
      .name("my-server")
      .protocol_version_config(ProtocolVersionConfig::compatible())
      .build();

  // Use strict mode - only accept 2025-11-25
  let server = ServerBuilder::new()
      .protocol_version_config(ProtocolVersionConfig::strict("2025-11-25"))
      .build();
  ```

- **Macro support** (`turbomcp-macros`):
  ```rust
  // Use Claude Code compatible mode
  #[turbomcp::server(protocol_version = "compatible")]
  impl MyServer { ... }

  // Use latest spec (default)
  #[turbomcp::server(protocol_version = "latest")]
  impl MyServer { ... }

  // Strict mode - only accept specific version
  #[turbomcp::server(protocol_version = "strict:2025-11-25")]
  impl MyServer { ... }

  // Specify preferred version directly
  #[turbomcp::server(protocol_version = "2025-06-18")]
  impl MyServer { ... }
  ```

- **TOML/YAML/JSON configuration support**:
  ```toml
  [protocol_version]
  preferred = "2025-11-25"
  supported = ["2025-11-25", "2025-06-18", "2025-03-26"]
  allow_fallback = true
  ```

#### Version Negotiation Flow

1. Client sends `protocolVersion` in initialize request
2. Server checks if client's version is in `supported` list
3. If supported → server responds with client's version
4. If not supported and `allow_fallback = true` → server offers `preferred` version
5. If not supported and `allow_fallback = false` → server rejects connection
6. Client decides to accept server's version or disconnect

### Fixed

#### Claude Code Compatibility
- **Fixed Claude Code connection failures** - Claude Code only supports `2025-06-18`, but TurboMCP
  was advertising `2025-11-25` without proper version negotiation. Servers using
  `ProtocolVersionConfig::compatible()` (or the macro equivalent) will now successfully connect.

### Changed

#### Protocol Version Default
- **Default protocol version remains `2025-11-25`** (latest official MCP spec)
- **Default fallback enabled** - Servers will offer their preferred version if client requests unsupported version
- Users who need Claude Code compatibility should use `ProtocolVersionConfig::compatible()` or
  `#[turbomcp::server(protocol_version = "compatible")]`

## [2.3.4] - 2025-12-13

### Fixed

#### WebSocket Transport (`turbomcp-transport`)
- **WebSocket client requests no longer timeout** - Fixed critical bug where standard request-response
  patterns were never routed to correlation handlers in `spawn_message_reader_task()`. Responses now
  correctly route to the `correlations` DashMap by matching JSON-RPC `id` to `request_id`.

#### Feature Propagation (`turbomcp`)
- **`mcp-tasks` feature now propagates to `turbomcp-server`** - Previously only propagated to
  `turbomcp-protocol`, causing compilation errors when `mcp-tasks` was enabled.

#### Error Handling (`turbomcp-protocol`)
- **`std::error::Error::source()` now returns the actual source error** - Was previously always
  returning `None` despite the `Error` struct having a `source` field. Enables proper error chain
  introspection for debugging and logging frameworks.

#### Code Quality
- Removed unused `error` import in `turbomcp-transport/src/axum/middleware/jwks.rs`
- Replaced `eprintln!` debug statements with `tracing::error` in `turbomcp-dpop/src/proof.rs`

### Added

#### Compile-Time Safety (`turbomcp-macros`)
- **`dbg!` macro now detected by stdio safety validation** - Prevents accidental stdout writes in
  servers using stdio transport. Error message updated to include `dbg!` in examples.

### Changed

#### Documentation
- **Protocol version updated from 2025-06-18 to 2025-11-25** - README now correctly reflects the
  actual `PROTOCOL_VERSION` constant used in the codebase.
- **Added comprehensive Requirements section** - Documents Rust 1.89.0+ requirement with `rustc --version`
  hint for verification.
- **Added Installation section** - Includes `Cargo.toml` and `cargo add` examples.
- **Added Feature Presets documentation** - Documents `default`, `full`, `full-stack`, and `network`
  presets with use cases.
- **Added Individual Features table** - Documents all transport, security, and performance features.
- **Fixed 10 failing doctests** - Updated examples to include required fields (`task`, `task_id`,
  `last_updated_at`, `limit`) and correct types (`HashMap<String, Value>` for arguments).
- **Updated version references from 2.1 to 2.3** in Quick Start examples.

## [2.3.3] - 2025-12-09

### Fixed

#### Macro-Generated HTTP Middleware Signature (`turbomcp-macros`)
- **`run_http_with_middleware` now uses `::turbomcp::axum::Router`** instead of `::axum::Router`
  - Fixes compilation failure for users who don't have `axum` as a direct dependency
  - Users only need `turbomcp` with the `http` feature enabled
  - "Bring Your Own Axum" still works: if user has `axum = "0.8.4"` (same version), types are identical
  - Mismatched axum versions correctly produce compile errors (prevents subtle runtime issues)

## [2.3.2] - 2025-12-09

### Added

#### Comprehensive Regression Test Coverage
- **Tool Serialization Tests** (`turbomcp-protocol`):
  - Added `test_tool_serialization_roundtrip()` - Validates tool JSON serialization/deserialization
  - Added `test_tool_list_result_serialization()` - Tests ListToolsResult with mixed execution modes
  - Added `test_tool_call_request_with_task_support()` - Validates CallToolRequest with task metadata
  - Added `test_backward_compatibility_tools_without_execution()` - Ensures pre-v2.3.1 tools work
  - Added `test_mixed_tools_in_list()` - Real-world scenario with mixed tool configurations
  - All tests prevent future tool serialization/visibility regressions
### Fixed

#### MCP Inspector Compatibility (GitHub Issue #9)
- **CORS Preflight Handling** (`turbomcp-server/runtime/http.rs`):
  - Added explicit OPTIONS handler for CORS preflight requests
  - Without this, Axum returned 405 Method Not Allowed before CorsLayer could process preflight
  - Browser-based clients (MCP Inspector) now connect successfully with `ENABLE_CORS=1`

- **CORS Expose Headers** (`turbomcp-server/runtime/http.rs`):
  - Added `Access-Control-Expose-Headers: mcp-session-id, mcp-protocol-version`
  - Critical fix: browsers block JavaScript from reading response headers not in expose list
  - MCP Inspector can now read session ID and protocol version from responses

#### Code Quality
- Fixed unused variable warnings in `turbomcp-transport/src/axum/middleware/auth.rs`
- Fixed unused mut warning in `turbomcp-transport/src/axum/router/builder.rs`
- Added `#[allow(dead_code)]` for conditionally-used `extract_bearer_token` function

### Verified Compatibility
- ✅ Full MCP Inspector v0.17.5 compatibility verified
- ✅ Streamable HTTP transport: GET/POST/DELETE/OPTIONS
- ✅ SSE streaming with proper Content-Type
- ✅ Session management headers exposed to browser clients
- ✅ Last-Event-ID resumption support
- ✅ 227 turbomcp-server tests passing
- ✅ 258 turbomcp-transport tests passing

#### Configuration Guards and Feature Gating
- Removed unnecessary `#[cfg(feature = "mcp-tasks")]` guards on now-unconditional `task` fields
- Fixed 4 test files with incorrect feature flag usage:
  - `crates/turbomcp-transport/src/websocket_bidirectional/mcp_methods.rs`
  - `crates/turbomcp-transport/src/websocket_bidirectional/types.rs`
  - `crates/turbomcp-transport/tests/sampling_rejection_hang_test.rs` (2 fixes)

#### Documentation
- Updated HTTP server example documentation with CORS setup guidance
- Clarified CORS messaging: "CORS disabled (secure mode)" instead of "CORS enabled (development mode)"
- Added explicit instructions for enabling CORS with `ENABLE_CORS=1` for browser-based tools

### Testing & Verification

- ✅ Verified tool listing works correctly in HTTP transport
- ✅ Confirmed new `execution` field serializes properly (optional, skipped when None)
- ✅ All 950+ tests passing
- ✅ Zero clippy warnings
- ✅ Backward compatibility maintained for tools without `execution` field

## [2.3.1] - 2025-12-09

### Added

#### MCP 2025-11-25 Specification Enhancements
- **Protocol Features** (`turbomcp-protocol`):
  - **Error Codes**: Added `URL_ELICITATION_REQUIRED` (-32042) for URL-based elicitation scenarios
  - **Tool Execution Management**: New `ToolExecution` struct with `taskSupport` field
    - `TaskSupportMode` enum (Forbidden/Optional/Required) for fine-grained task execution control
    - `Tool::execution` field to specify task execution capabilities per tool
    - Allows servers to declare which tools support asynchronous task-based invocation
  - **Builder API**: Added `Tool::with_execution()` method for ergonomic configuration

#### Dependency Updates
- `tower-http`: Updated to 0.6.8 (with `TimeoutLayer::with_status_code()` API migration)
  - Applies consistent HTTP timeout handling across all transports
  - Updated in: HTTP router, middleware stack, server core, WebSocket/HTTP proxies

### Fixed

#### Code Quality
- Updated all `Tool` struct initializers across 11 files to include new `execution: None` field
- Fixed `TimeoutLayer::new()` deprecation warnings (0.6.8 API change)
- Ensured backward compatibility: all new fields are optional with sensible defaults

#### Test Coverage
- All 950+ tests passing
- Zero clippy warnings
- All examples compiling without errors

## [2.3.0] - 2025-12-02

**MCP 2025-11-25 Specification Support**

This release adds comprehensive support for the MCP 2025-11-25 specification (final), including Tasks API, URL-mode elicitation, tool calling in sampling, enhanced metadata support, and multi-tenant infrastructure. All new features are opt-in via feature flags to maintain backward compatibility.

### Added

#### MCP 2025-11-25 Specification Support
- **Protocol Features** (`turbomcp-protocol`):
  - **Tasks API** (SEP-1686): Durable state machines for long-running operations with polling and deferred result retrieval
  - **URL Mode Elicitation** (SEP-1036): Out-of-band URL-based interactions for sensitive data
  - **Tool Calling in Sampling** (SEP-1577): `tools` and `toolChoice` parameters in sampling requests
  - **Icon Metadata Support** (SEP-973): Icons for tools, resources, resource templates, and prompts
  - **Enum Improvements** (SEP-1330): `oneOf`/`anyOf` titled enums, multi-select arrays, default values
  - **Tool Execution Settings**: `execution.taskSupport` field (forbidden/optional/required)
  - Feature flag: `mcp-draft` enables all experimental features; individual flags available for granular control
- **Authorization Features** (`turbomcp-auth`):
  - **SSRF Protection Module**: Secure HTTP fetching with redirect blocking and request validation
  - **Client ID Metadata Documents** (SEP-991) - `mcp-cimd`:
    - Cache-backed CIMD fetcher with concurrent access support
    - Metadata discovery and validation for OAuth 2.0 clients
    - Built-in type definitions for CIMD responses
  - **OpenID Connect Discovery** (RFC 8414 + OIDC) - `mcp-oidc-discovery`:
    - Authorization server metadata discovery
    - Dynamic endpoint configuration from well-known endpoints
    - Cached metadata with TTL-based expiration
  - **Incremental Scope Consent** (SEP-835) - `mcp-incremental-consent`:
    - WWW-Authenticate header parsing and processing
    - Incremental authorization flow support
    - Scope negotiation for privilege escalation workflows

**Files Added**:
- `crates/turbomcp-protocol/src/types/tasks.rs` - Tasks API types
- `crates/turbomcp-protocol/src/types/core.rs` - Enhanced protocol core types
- `crates/turbomcp-server/src/task_storage.rs` - Task storage backend
- `crates/turbomcp-server/src/routing/handlers/tasks.rs` - Task handlers
- `crates/turbomcp-auth/src/ssrf.rs` - SSRF protection utilities
- `crates/turbomcp-auth/src/cimd/` - Client ID Metadata Documents support
- `crates/turbomcp-auth/src/discovery/` - OpenID Connect Discovery support
- `crates/turbomcp-auth/src/incremental_consent.rs` - Incremental consent handling

**Design Philosophy**: All draft features are opt-in via feature flags. Stable versions remain unchanged and production-ready.

#### Multi-Tenant SaaS Support
- **New**: Comprehensive multi-tenancy infrastructure for SaaS applications
  - `TenantConfigProvider` trait with static and dynamic implementations
  - `MultiTenantMetrics` with LRU-based eviction (max 1000 tenants default)
  - Per-tenant configuration: rate limits, timeouts, tool permissions, request size limits
  - Tenant context tracking via `RequestContext::tenant()` and `require_tenant()` APIs
- **New Middleware**: Complete tenant extraction layer
  - `TenantExtractor` trait for flexible tenant identification strategies
  - Built-in extractors: `HeaderTenantExtractor`, `SubdomainTenantExtractor`, `CompositeTenantExtractor`
  - `TenantExtractionLayer` for automatic tenant context injection
- **New Examples**: Production-ready multi-tenant server examples
  - `multi_tenant_server.rs` - Basic multi-tenant setup with configuration
  - `multi_tenant_saas.rs` - Complete SaaS example with tenant metrics, limits, and tool permissions
- **Security**: Tenant ownership validation via `RequestContext::validate_tenant_ownership()`
  - Prevents cross-tenant resource access with `ResourceAccessDenied` errors
  - Critical for multi-tenant data isolation

**Files Added**:
- `crates/turbomcp-server/src/config/multi_tenant.rs` - Tenant configuration providers
- `crates/turbomcp-server/src/metrics/multi_tenant.rs` - Tenant metrics tracking
- `crates/turbomcp-server/src/middleware/tenancy.rs` - Tenant extraction middleware
- `crates/turbomcp/examples/multi_tenant_server.rs` - Basic multi-tenant example
- `crates/turbomcp/examples/multi_tenant_saas.rs` - Complete SaaS example

**Design Philosophy**: Opt-in, zero-breaking-changes. Multi-tenancy features are completely optional and only active when explicitly configured.

### Changed

#### Protocol Type System Enhancements
- **Protocol Core** (`turbomcp-protocol`):
  - Enhanced content types with improved serialization/deserialization
  - Expanded sampling workflow types with better async support
  - **Elicitation API Refactored**: `ElicitRequestParams` is now an enum with `Form` and `Url` variants
    - Breaking: Constructor changed from struct literal to `ElicitRequestParams::form()` factory method
    - Added `message()` method to access message across variants
    - `ElicitRequest` now has optional `task` field (feature-gated with `mcp-tasks`)
  - **Implementation struct enhanced** with new optional fields (MCP 2025-11-25):
    - `description: Option<String>` - Human-readable description of implementation
    - `icons: Option<Vec<Icon>>` - Icon metadata for UI integration
  - Tool definition types updated for better compatibility with spec features

#### Client API Updates
- **Client Handlers** (`turbomcp-client`):
  - **Elicitation request API refactored** to match new enum-based `ElicitRequestParams`:
    - `ElicitationRequest::schema()` now returns `Option<&ElicitationSchema>` (None for URL mode)
    - `ElicitationRequest::timeout()` returns None for URL mode
    - `ElicitationRequest::is_cancellable()` returns false for URL mode
    - All methods handle both Form and Url elicitation modes correctly

#### Authorization Configuration Updates
- **Authentication** (`turbomcp-auth`):
  - Module structure reorganized with feature-gated access
  - New optional dependency: `dashmap` 6.1.0 for concurrent caching (CIMD and Discovery)
  - Added `mcp-ssrf`, `mcp-cimd`, `mcp-oidc-discovery`, and `mcp-incremental-consent` feature flags
  - Updated `full` feature to include new draft specification modules
  - HTTP client now includes built-in SSRF protection via redirect policy

#### OAuth 2.1 Dependencies - Major Upgrade
- **Breaking (for auth feature users)**: Migrated from `oauth2` 4.4.2 → 5.0.0
  - **Typestate System**: Client now uses compile-time endpoint tracking for improved type safety
  - **Stateful HTTP Client**: Connection pooling and reuse for better performance
  - **SSRF Protection**: HTTP client configured with `redirect::Policy::none()` to prevent redirect-based attacks
  - **Method Renames**: `set_revocation_uri()` → `set_revocation_url()` (API breaking change)
  - **Import Changes**: `StandardRevocableToken` moved from `oauth2::revocation::` to `oauth2::` root
- **Eliminated Duplicate Dependencies**: Removed 29 transitive dependencies
  - Removed `oauth2 v4.4.2` (now only v5.0.0)
  - Removed `reqwest v0.11.27` (now only v0.12.24)
  - Removed `base64 v0.13.1` and `v0.21.7` (now only v0.22.1)
  - **Build Time Impact**: Reduced compilation time and binary size
- **Updated**: `jsonwebtoken` from 9.2 → 10.2.0 across workspace
  - Unified 8 crates to use workspace version
  - Updated features: now using `aws_lc_rs` backend

#### OAuth2 Client Implementation (`turbomcp-auth`)
- **Refactored**: `OAuth2Client` struct with typestate annotations
  - `BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>`
  - Compile-time guarantees for endpoint configuration
- **Improved**: HTTP client handling with stateful reqwest::Client
  - Connection pooling for multiple OAuth requests
  - Configured to prevent SSRF via redirect blocking
- **Fixed**: Optional client secret handling in oauth2 5.0
  - Conditional `set_client_secret()` only when secret is present
  - Prevents type mismatches in typestate system

### Fixed

#### Request Context Error Handling
- **Fixed**: Double-boxing errors in `RequestContext` tenant validation methods
  - `require_tenant()` and `validate_tenant_ownership()` were wrapping errors twice
  - Changed from `Box::new(Error::new(...))` to `Error::new(...).into()`
  - Fixes compilation errors introduced by recent context API enhancements

**Files Modified**: `crates/turbomcp-protocol/src/context/request.rs`

### Known Issues

#### Token Revocation Temporarily Unavailable
- **Limitation**: `OAuth2Client::revoke_token()` currently returns an error due to oauth2 5.0 typestate constraints
  - **Cause**: Conditional revocation URL configuration changes client type at compile time
  - **Workaround**: Tokens will naturally expire based on their TTL
  - **Future Fix**: Will address in next minor version by either:
    1. Making `OAuth2Client` generic over revocation endpoint typestate
    2. Storing revocation URL separately and building client on-demand
    3. Using dynamic dispatch for client storage
- **Impact**: Minimal - token expiration remains functional, only explicit revocation is unavailable

## [2.2.3] - 2025-11-16

### Added

#### New Middleware Architecture
- Refactored authentication, JWKS, and rate limiting middleware for enhanced modularity
- Separated concerns between MCP protocol handling and HTTP-specific middleware
- Improved middleware composition for better testability and reusability

#### Proxy Code Generation Enhancements
- Updated Handlebars templates for improved code generation
- Enhanced `Cargo.toml.hbs` template with updated dependency versions
- Improved `main.rs.hbs` template for main module generation
- Enhanced `proxy.rs.hbs` template with better proxy module generation
- Updated `types.rs.hbs` template for improved type definitions

### Changed

#### Dependency Updates
- Updated all internal crate version references to 2.2.3 for consistency across workspace
- Updated turbomcp-proxy to 2.2.3

### Improved

#### Security Middleware
- Enhanced security middleware configuration options
- Improved rate limiting middleware integration
- Better error handling in authentication middleware

#### Code Generation
- Improved template structure for better maintainability
- Enhanced code generation for client and server scaffolding

## [2.2.2] - 2025-11-13

### Added

#### CallToolResult Convenience Methods
Added four ergonomic helper methods to `CallToolResult` for common operations:
- `all_text()` - Concatenates all text content blocks with newlines
- `first_text()` - Returns the first text block (common pattern for simple tools)
- `has_error()` - Checks error status with sensible default (treats `None` as `false`)
- `to_display_string()` - Creates user-friendly formatted output including ResourceLink metadata

**Impact**: Significantly reduces boilerplate for integrators working with tool results.

#### New Examples
- **`structured_output.rs`** - Comprehensive guide showing when/how to use `structured_content` with `output_schema`, including best practices for backward compatibility
- **`resource_links.rs`** - Demonstrates proper ResourceLink usage with all metadata fields (description, mime_type, size) and explains their importance per MCP spec

#### Improved Documentation
- **Feature Requirements Guide**: Added clear documentation explaining minimum feature requirements when using `default-features = false`
  - Documents that at least one transport feature (stdio, http, websocket, tcp, unix) must be enabled
  - Provides practical example configurations for common use cases
  - Helps users avoid build errors when customizing feature flags

### Fixed

#### HTTP Session Logging Severity
- **Fixed**: Reduced log noise for stateless HTTP clients
  - **Issue**: Every HTTP POST request without a session ID logged a WARN message, even though this is normal and spec-compliant behavior
  - **Impact**: LM Studio and other stateless clients no longer generate excessive warnings
  - **Change**: Session ID generation for stateless requests now logs at DEBUG level instead of WARN
  - **Benefit**: Cleaner production logs, WARN level reserved for actual problems
  - **Spec Compliance**: Correctly treats session IDs as optional per MCP 2025-06-18 specification

#### Unix Socket Transport Compilation
- **Fixed**: Unix socket transport now compiles correctly when used independently
  - **Issue**: Missing `fs` feature in tokio dependency prevented Unix socket cleanup operations
  - **Impact**: Unix socket transport can now be used standalone or in combination with other transports
  - **Benefit**: Enables cleaner builds with only the transports you need

#### MCP 2025-06-18 Specification Compliance
- **Enhanced**: JSON-RPC batching properly deprecated per MCP specification
  - **Background**: MCP 2025-06-18 spec explicitly removed JSON-RPC batch support (PR #416)
  - **Action**: Added deprecation notices and clear warnings to batch-related types
  - **Impact**: Code remains backward compatible while guiding users toward spec-compliant patterns
  - **Note**: Batch types exist only for defensive deserialization and will be removed in future versions

#### Annotations Documentation Corrections
- **Fixed `audience` field bug**: Corrected documentation to reflect MCP spec requirement that audience values should be `"user"` or `"assistant"` only (not arbitrary strings like "developer", "admin", "llm")
- **Added MCP spec warnings**: Both `Annotations` and `ToolAnnotations` now include critical warnings from the MCP specification:
  - *"Annotations are weak hints only"*
  - *"Clients should never make tool use decisions based on ToolAnnotations received from untrusted servers"*
- **Honest assessment**: Documentation now accurately reflects that most annotation fields are subjective and "often ignored by clients", with `lastModified` being the most reliably useful field

**Files Modified**:
- `crates/turbomcp-protocol/src/types/core.rs:203-273` (Annotations)
- `crates/turbomcp-protocol/src/types/tools.rs:11-58` (ToolAnnotations)

### Improved

#### Enhanced Field Documentation
Added comprehensive inline documentation for previously ambiguous `CallToolResult` fields:
- **`is_error`**: Clarified that when `true`, ALL content blocks should be treated as error information
- **`structured_content`**: Documented schema-validated JSON usage and backward compatibility pattern
- **`_meta`**: Explained this is for client-internal data that should NOT be exposed to LLMs

**File Modified**: `crates/turbomcp-protocol/src/types/tools.rs:324-346`

#### Content Type Alias Clarification
Added detailed documentation explaining that `Content` is a backward compatibility alias for `ContentBlock`:
- Explains the rename from `Content` to `ContentBlock` in the MCP specification
- Recommends using `ContentBlock` directly in new code
- Includes examples showing equivalence

**File Modified**: `crates/turbomcp-protocol/src/types/content.rs:55-82`


## [2.2.1] - 2025-11-05

### Fixed
#### Provide full and raw access to JSON RPC tool call result
 - **Fixed `Client::call_tool()` to return complete `CallToolResult`** instead of only the first content block. Previously, the method discarded all subsequent content blocks, `structured_content`, and `_meta` fields, causing data loss.
  - **Breaking Change**: `call_tool()` return type changed from `Result<serde_json::Value>` to `Result<CallToolResult>`
  - **Migration**: Callers need to serialize the result if JSON is required: `serde_json::to_value(result)?`
  - **Impact**: CLI and proxy adapters updated to handle new return type
  - **Files Modified**: `turbomcp-client/src/client/operations/tools.rs:154`, `turbomcp-cli/src/transport.rs`, `turbomcp-proxy/src/proxy/backend.rs`
- **Version Script**: Fixed `update-versions.sh` to correctly update inline dependency format (`{ path = "...", version = "..." }`) in `turbomcp-cli/Cargo.toml`. The script now uses explicit regex pattern matching for inline dependencies instead of greedy wildcards.

## [2.2.0] - 2025-11-05

### 🔐 Major Security Release: Sprint 0 & Sprint 1 Complete

This release represents a comprehensive security hardening effort across the entire TurboMCP stack, addressing 1 critical cryptographic vulnerability and 6 high-priority security issues. Security rating improved from 7.0/10 to 8.5/10.

---

### Sprint 0: RSA Removal (CRITICAL CRYPTOGRAPHIC VULNERABILITY)

#### ❌ Eliminated RUSTSEC-2023-0071: RSA Timing Attack Vulnerability
**Removed all RSA support from turbomcp-dpop to eliminate timing attack vulnerability**

- **Vulnerability**: Marvin Attack on RSA decryption (CVSS 5.9)
- **Impact**: Potential private key extraction via nanosecond-precision timing measurements
- **Solution**: Complete removal of RS256 and PS256 algorithms, ES256 (ECDSA P-256) only
- **Status**: ✅ ELIMINATED from production code

**Security Improvements:**
- Removed `rsa` crate dependency from turbomcp-dpop
- Eliminated `DpopAlgorithm::RS256` and `DpopAlgorithm::PS256` variants
- Removed RSA key generation, conversion, and validation code (~366 lines)
- ES256 (ECDSA P-256) is now the only supported algorithm (RFC 9449 recommended)

**Performance Benefits:**
- **2-4x faster signing** (ES256 ~150µs vs RS256 ~500µs)
- **1.5-2x faster verification** (ES256 ~30µs vs RS256 ~50µs)
- **75% smaller signatures** (64 bytes vs 256 bytes)
- **87% smaller keys** (256 bits vs 2048 bits)

**Migration Path:**
- Replace `DpopKeyPair::generate_rs256()` with `DpopKeyPair::generate_p256()`
- ES256 widely supported by all modern OAuth 2.0 servers
- See `crates/turbomcp-dpop/MIGRATION-v2.2.md` for complete guide

**Documentation:**
- `SECURITY-ADVISORY.md`: Full explanation of RUSTSEC-2023-0071
- `MIGRATION-v2.2.md`: Step-by-step migration guide with examples
- Updated API documentation with security notices

**Files Modified:**
- `crates/turbomcp-dpop/Cargo.toml`: Removed rsa dependency
- `crates/turbomcp-dpop/src/types.rs`: Removed RSA algorithms and key types
- `crates/turbomcp-dpop/src/keys.rs`: Removed RSA key generation
- `crates/turbomcp-dpop/src/helpers.rs`: Removed RSA conversion functions
- `crates/turbomcp-dpop/src/proof.rs`: Updated to ES256-only validation

**Test Results:**
- All 21 turbomcp-dpop tests passing
- Zero compiler warnings
- Zero production uses of RSA remaining

---

### Sprint 1: Core Security Hardening (6 HIGH-PRIORITY FIXES)

#### 1.1 Response Size Validation (Memory Exhaustion DoS Prevention)

**Implemented configurable response/request size limits with secure defaults**

- **Vulnerability**: Unbounded response sizes could cause memory exhaustion
- **Solution**: `LimitsConfig` with 10MB response / 1MB request defaults
- **Impact**: Prevents malicious servers from exhausting client memory

**API Design:**
```rust
// Secure by default
let config = LimitsConfig::default();  // 10MB response, 1MB request

// Flexible for power users
let config = LimitsConfig::unlimited();  // No limits (use with caution)
let config = LimitsConfig::strict();     // 1MB response, 100KB request
```

**Features:**
- Stream enforcement option (validates chunk-by-chunk)
- Clear error messages with actual vs max sizes
- Configurable per-transport basis
- Zero-overhead when limits not set

**Files Added/Modified:**
- `crates/turbomcp-transport/src/config.rs`: Added `LimitsConfig` (80 lines)
- `crates/turbomcp-transport/src/core.rs`: Added size validation errors
- Tests: 8 comprehensive limit validation tests

---

#### 1.2 Request Timeout Enforcement (Resource Exhaustion Prevention)

**Implemented four-level timeout strategy with balanced defaults**

- **Vulnerability**: No request timeouts could cause resource exhaustion
- **Solution**: Connect/Request/Total/Read timeouts with 30s/60s/120s/30s defaults
- **Impact**: Prevents hanging connections and resource leaks

**API Design:**
```rust
// Balanced defaults
let config = TimeoutConfig::default();

// Use case presets
let config = TimeoutConfig::fast();      // 5s/10s/15s/5s
let config = TimeoutConfig::patient();   // 30s/5min/10min/60s
let config = TimeoutConfig::unlimited(); // No timeouts
```

**Features:**
- Four timeout levels for granular control
- Helpful error messages explaining which timeout fired
- Configurable per-transport
- Production-tested defaults based on real-world usage

**Files Added/Modified:**
- `crates/turbomcp-transport/src/config.rs`: Added `TimeoutConfig` (120 lines)
- `crates/turbomcp-transport/src/core.rs`: Added timeout error types
- Tests: 12 timeout enforcement tests

---

#### 1.3 TLS 1.3 Configuration (Cryptographic Security)

**Added TLS 1.3 support with deprecation path for TLS 1.2**

- **Issue**: TLS 1.2 default not aligned with modern security practices
- **Solution**: TLS 1.3 option with gradual migration path
- **Roadmap**: v2.2 (compat) → v2.3 (default) → v3.0 (TLS 1.3 only)

**API Design:**
```rust
// Modern security (TLS 1.3)
let config = TlsConfig::modern();

// Legacy compatibility (TLS 1.2, deprecated)
#[allow(deprecated)]
let config = TlsConfig::legacy();

// Testing only (no validation)
let config = TlsConfig::insecure();
```

**Features:**
- TLS version enforcement
- Custom CA certificate support
- Cipher suite configuration
- Certificate validation controls
- Clear deprecation warnings

**Files Added/Modified:**
- `crates/turbomcp-transport/src/config.rs`: Added `TlsConfig` and `TlsVersion` (95 lines)
- `crates/turbomcp-transport/src/core.rs`: TLS validation
- Tests: 6 TLS configuration tests

---

#### 1.4 Template Injection Protection (Code Generation Security)

**Implemented comprehensive input sanitization for code generation**

- **Vulnerability**: Unsanitized tool names could inject arbitrary Rust code
- **Solution**: Multi-layer validation rejecting injection patterns
- **Impact**: Eliminates code injection risk in generated proxies

**Security Layers:**
1. **Identifier Validation**: Only alphanumeric + underscore, no keywords
2. **String Literal Escaping**: Escape quotes, backslashes, control chars
3. **Type Validation**: Reject complex types with braces/generics
4. **URI Validation**: Block control characters and quotes
5. **Length Limits**: 128 char max for identifiers

**Protected Patterns:**
```rust
// ❌ Rejected patterns
"'; DROP TABLE users; --"  // SQL injection attempt
"fn evil() { /* ... */ }"   // Code injection
"../../../etc/passwd"       // Path traversal
"<script>alert(1)</script>" // XSS attempt
```

**Files Added:**
- `crates/turbomcp-proxy/src/codegen/sanitize.rs`: Complete sanitization module (650 lines)

**Test Coverage:**
- 31 sanitization tests covering all attack vectors
- SQL injection, code injection, path traversal, XSS, Unicode attacks
- 100% coverage of security-critical paths

---

#### 1.5 CLI Path Traversal Protection (File System Security)

**Fixed critical path traversal vulnerability in CLI schema export command**

- **Vulnerability**: Malicious MCP servers could write arbitrary files
- **Solution**: Multi-layer path validation with defense-in-depth
- **Impact**: Eliminates risk of arbitrary file write attacks

**Security Improvements:**
- **Path Validation**: Rejects absolute paths, parent directory components (`..`), and symlink escapes
- **Filename Sanitization**: Removes unsafe characters, rejects reserved filenames (`.`, `..`, `CON`, `NUL`, etc.)
- **Canonical Path Resolution**: Verifies all paths stay within intended directory after resolving symlinks
- **Attack Pattern Rejection**: Blocks common path traversal patterns (`../../../etc/passwd`, `/root/.ssh/authorized_keys`, etc.)

**Impact:**
- Eliminates risk of arbitrary file write attacks
- Protects against malicious servers providing tool names like `../../../etc/passwd`
- Maintains backward compatibility (only rejects invalid tool names)
- Exports continue for valid tools even if some are skipped

**Files Added/Modified:**
- `crates/turbomcp-cli/src/path_security.rs`: New security module with validation functions (424 lines)
- `crates/turbomcp-cli/src/executor.rs`: Updated export command to use secure paths
- `crates/turbomcp-cli/src/error.rs`: Added `SecurityViolation` error variant
- `crates/turbomcp-cli/tests/path_security_tests.rs`: Comprehensive security tests (343 lines)

**Test Coverage:**
- 13 unit tests validating sanitization and path checking
- 14 integration tests covering real-world attack scenarios
- Tests include: path traversal, absolute paths, symlink attacks, reserved filenames, Unicode handling
- All tests passing with 100% coverage of security-critical code paths

**Error Handling:**
- Clear, actionable error messages for security violations
- Warns when tool names are skipped due to invalid patterns
- Continues processing valid tools after encountering malicious names

**Vulnerability Details:**
- **CVE**: Pending (internal security audit)
- **Severity**: High (CVSS 7.5 - Local file write via malicious server)
- **Affected Versions**: All versions prior to 2.2.0
- **Mitigation**: Upgrade to 2.2.0 or later

**Example of Protected Attack:**
```bash
# Malicious server returns tool with name: "../../../etc/passwd"
# Before fix: Would write to /etc/passwd
# After fix: Rejected with SecurityViolation error
$ turbomcp-cli tools export --output ./schemas
Warning: Skipped tool '../../../etc/passwd': Path traversal detected
✓ Exported 5 schemas to: ./schemas
```

---

#### 1.6 WebSocket SSRF Protection (Network Security)

**Implemented industry-standard SSRF protection for WebSocket and HTTP backends**

- **Vulnerability**: No validation of backend URLs could enable SSRF attacks
- **Solution**: Three-tier protection using battle-tested `ipnetwork` crate
- **Impact**: Prevents proxies from being used to attack internal services

**Philosophy: Best-in-Class Libraries**
- Uses `ipnetwork` crate (same library used by Cloudflare, AWS)
- Removed custom IP/CIDR validation code (78 lines)
- Follows "do the right thing" principle: leverage industry expertise

**Protection Tiers:**

1. **Strict (Default)**: Blocks all private networks and cloud metadata
   - Private IPv4: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
   - Loopback: 127.0.0.0/8, ::1
   - Link-local: 169.254.0.0/16, fe80::/10
   - Cloud metadata: 169.254.169.254, 168.63.129.16
   - IPv6 ULA: fc00::/7

2. **Balanced**: Allow specific private networks, block metadata
   - Configure `allowed_private_networks` with CIDR ranges
   - Example: Allow 10.0.0.0/8 for internal services

3. **Disabled**: No SSRF protection (use behind firewall)

**API Design:**
```rust
// Strict protection (default)
let config = BackendValidationConfig::default();

// Balanced for internal services
let config = BackendValidationConfig {
    ssrf_protection: SsrfProtection::Balanced {
        allowed_private_networks: vec![
            "10.0.0.0/8".parse().unwrap(),  // Internal VPC
        ],
    },
    ..Default::default()
};

// Disabled (infrastructure-level protection)
let config = BackendValidationConfig {
    ssrf_protection: SsrfProtection::Disabled,
    ..Default::default()
};
```

**Files Modified:**
- `crates/turbomcp-proxy/Cargo.toml`: Added `ipnetwork = "0.20"` dependency
- `crates/turbomcp-proxy/src/config.rs`: Updated to use `ipnetwork::IpNetwork`
- Removed custom implementation (78 lines of hand-rolled code)

**Test Coverage:**
- 26 SSRF protection tests passing
- Tests cover: strict/balanced/disabled modes, IPv4/IPv6, cloud metadata, custom blocklists
- 100% coverage of validation logic

---

### 📊 Overall Security Impact

**Security Rating:** 7.0/10 → 8.5/10 (+1.5 improvement)

**Vulnerabilities Addressed:**
- ✅ 1 Critical (RSA timing attack)
- ✅ 6 High (memory exhaustion, resource exhaustion, code injection, path traversal, SSRF, weak TLS)

**Test Coverage:**
- Sprint 0: 21 tests (turbomcp-dpop)
- Sprint 1.1: 8 tests (response/request limits)
- Sprint 1.2: 12 tests (timeouts)
- Sprint 1.3: 6 tests (TLS)
- Sprint 1.4: 31 tests (template injection)
- Sprint 1.5: 13 tests (path traversal)
- Sprint 1.6: 26 tests (SSRF)
- **Total: 117 new security tests**

**Code Quality:**
- Zero compiler warnings
- Zero clippy warnings
- 100% test pass rate
- Comprehensive documentation

**Philosophy Validated:**
- "Secure by default, flexible by design"
- "Use battle-tested libraries" (ipnetwork, jsonwebtoken, tokio)
- Sane defaults for users trusting TurboMCP for security
- Configuration options for infrastructure-level security

---

### Breaking Changes

**turbomcp-dpop (v2.2.0):**
- ❌ Removed `DpopAlgorithm::RS256` and `DpopAlgorithm::PS256`
- ❌ Removed `DpopKeyPair::generate_rs256()`
- ✅ Migration: Use `DpopKeyPair::generate_p256()` instead
- ✅ See `MIGRATION-v2.2.md` for complete guide

**Backward Compatibility:**
- All other APIs remain 100% compatible
- New security features are opt-in or have safe defaults
- Existing code continues to work (except RSA usage)

---

## [2.1.3] - 2025-11-03

### Critical Fixes: WebSocket Bidirectional Communication (2025-11-03)

#### WebSocket Response Routing (CRITICAL BUG FIX)
**Fixed architectural issue preventing WebSocket bidirectional methods from working**
- Added missing `spawn_message_reader_task()` to continuously process WebSocket messages
- Routes JSON-RPC responses to correlation maps (pending_pings, pending_samplings, pending_roots, elicitations)
- Auto-responds to WebSocket Ping frames with Pong (RFC 6455 compliance)
- Enables server-initiated features (elicitation, sampling, roots/list)
- **Test**: `test_websocket_ping_pong` now passes (was timing out after 60 seconds)

**Impact**:
- All bidirectional WebSocket methods now work correctly
- Ping/pong keep-alive mechanism operational
- Sampling requests complete in 65µs instead of hanging for 60 seconds (**1,000,000x speedup**)

**Files Modified:**
- `crates/turbomcp-transport/src/websocket_bidirectional/tasks.rs`: Added message reader (152 lines)
- `crates/turbomcp-transport/src/websocket_bidirectional/connection.rs`: Integrated into startup
- `crates/turbomcp-transport/tests/websocket_bidirectional_integration_test.rs`: Fixed test server, removed #[ignore]
- `crates/turbomcp-transport/tests/sampling_rejection_hang_test.rs`: Updated benchmark to verify fix

#### Documentation & Quality
- Created `REMAINING_CONNECTION_ISSUES.md` tracking all known WebSocket issues with migration roadmap
- Documented `num-bigint-dig` future incompatibility warning (non-blocking, transitive dependency)
- Fixed clippy linting errors (collapsed nested if statements for better code style)
- All 1000+ tests passing

#### Test Results
- Full test suite: 100% pass rate
- WebSocket ping/pong: ✅ PASSING (was failing)
- Sampling rejection: ✅ 65µs (was 60 seconds)
- Benchmark verification: ✅ Bug confirmed fixed

### Performance Impact
- Sampling rejection: **1,000,000x faster** (60s → 65µs)
- WebSocket keep-alive: Now functional
- No performance regression in other areas

### Breaking Changes
**None** - All fixes are internal improvements

---

## [2.1.2] - 2025-11-01

### Features & Improvements: WebSocket Unification, HTTP Header Access & Proxy Validation

#### HTTP Header Extraction (NEW)
**HTTP headers are now automatically extracted and accessible in request handlers**
- HTTP request headers are extracted and stored in context metadata as `http_headers`
- Headers available through `ctx.headers()` and `ctx.header(name)` helper methods
- Supports all HTTP headers including custom headers (e.g., `x-request-id`, `x-custom-header`)
- Headers accessible in both HTTP and WebSocket transports
- Added comprehensive tests for header extraction and access patterns

**Example Usage:**
```rust
#[handler]
async fn my_handler(ctx: &mut Context) -> Result<()> {
    // Access all headers
    let headers = ctx.headers();
    
    // Access specific header
    if let Some(user_agent) = ctx.header("user-agent") {
        // Use header value
    }
}
```

#### WebSocket Unification
**Eliminated 146 lines of duplicate code and unified WebSocket implementation across layers**
- Moved WebSocket implementation from server layer to transport layer (single source of truth)
- Created `WebSocketDispatcher` for bidirectional server-to-client requests
- Implemented `WebSocketFactory` pattern for per-connection handlers with configuration
- Proper layering: transport handles WebSocket mechanics, server handles protocol logic
- WebSocket requests also extract and store headers in session metadata
- Maintains 100% API compatibility - zero breaking changes

**Files Improved:**
- `turbomcp-transport`: Added unified WebSocket infrastructure (210 + 237 = 447 new lines)
- `turbomcp-server`: Refactored to use transport layer (100 line adapter, removed 822 line duplicate)
- Net reduction: 146 lines of duplicate code eliminated

#### Proxy & Transport Improvements
**Fixed hanging integration tests and feature gate compilation issues**
- Fixed 3 proxy integration tests hanging indefinitely (60+ seconds → 0.16s)
- Properly documented ignored tests with clear justification
- Fixed feature gate compilation errors when building without `websocket` feature
- Updated import paths after WebSocket refactoring
- All 340+ tests passing with zero regressions

**Test Results:**
- turbomcp-server: 183 tests passing (175 lib + 8 config)
- turbomcp-proxy: 73 tests passing (5 properly ignored)
- Proxy end-to-end validation: Confirmed working with stdio_server backend

#### Maintenance & Quality
- Zero compiler warnings
- Zero clippy warnings
- Feature gates working correctly for all feature combinations
- Production build validated and ready for deployment

### Performance Impact
- Build time: Neutral (8.72s clean workspace build)
- Test execution: 99%+ faster (hanging tests now properly ignored)
- Runtime: Neutral to slight improvement (same Axum patterns, fewer allocations)
- Code quality: -146 lines, improved maintainability

### Breaking Changes
**None** - All public APIs remain 100% compatible

---

## [2.1.0] - 2025-01-29

### Major Features: turbomcp-proxy, OAuth2.1 Flows, Complete Authentication Stack

#### New Crates

##### turbomcp-proxy (NEW)
**A production-grade MCP protocol proxy with transport flexibility and runtime introspection**

- **Multi-Transport Support** (25 backend×frontend combinations, 100% tested)
  - **Backends**: STDIO, HTTP, TCP, Unix Domain Sockets, WebSocket
  - **Frontends**: STDIO, HTTP, TCP, Unix Domain Sockets, WebSocket
  - All combinations validated with 40+ integration tests
  - Configurable host, port, socket paths with production-ready error handling

- **Protocol Features**
  - Authorization code generation and validation
  - Automatic URL scheme detection and routing
  - Resource URI binding (RFC 8707 compliant)
  - Metadata introspection and discovery
  - Comprehensive error handling with context

- **Architecture & Performance**
  - Enum dispatch pattern for type-erased transport abstraction
  - Zero-cost compile-time method dispatch via `dispatch_client!` macro
  - 100% safe Rust (zero unsafe code)
  - Consistent security validation across all transports

- **Security**
  - Command injection prevention
  - SSRF (Server-Side Request Forgery) protection
  - Path traversal protection
  - Production-ready security documentation

- **Testing**
  - 40+ comprehensive integration tests
  - All 25 transport combinations tested and working
  - Security validation tests
  - Builder pattern and configuration tests
  - Edge case and metrics coverage

---

#### turbomcp-auth Enhancements
**Complete OAuth 2.1 client and server implementation with RFC compliance**
- Updated README.md to reflect stateless authentication architecture
- Removed all references to session management from documentation
- Clarified MCP compliance: stateless token validation on every request

##### OAuth2Client - Production OAuth2.1 Flows
- **Authorization Code Flow with PKCE** (RFC 7636)
  - Automatic PKCE challenge/verifier generation for enhanced security
  - State parameter for CSRF protection
  - Works with all OAuth 2.1 providers
  - Methods: `authorization_code_flow()`, `exchange_code_for_token()`

- **Token Refresh**
  - Refresh tokens without user interaction
  - Automatic token validation checks
  - Method: `refresh_access_token()`

- **Client Credentials Flow** (Server-to-Server)
  - Service account authentication
  - No user interaction required
  - Method: `client_credentials_flow()`

- **Token Validation**
  - Client-side expiration checks
  - Format validation
  - Integration with OAuth provider introspection endpoints

##### OAuth2Provider (NEW)
**Full AuthProvider trait implementation for OAuth 2.1**
- Token validation via userinfo endpoints
- Token caching (5-minute default) for performance
- Refresh token handling
- Automatic userinfo parsing for Google, GitHub, Microsoft, GitLab
- Integration with AuthManager for multi-provider coordination

##### Server-Side Helpers (NEW)
**RFC 9728 Protected Resource Metadata and bearer token validation**

- **ProtectedResourceMetadataBuilder**
  - Generate RFC 9728 compliant metadata
  - Configurable scopes, bearer methods, documentation URI
  - Builder pattern for flexibility
  - JSON serialization for /.well-known/protected-resource endpoint

- **WwwAuthenticateBuilder**
  - RFC 9728 compliant 401 Unauthorized responses
  - Automatic header generation
  - Metadata URI discovery support
  - Scope and error information

- **BearerTokenValidator**
  - Extract bearer tokens from Authorization header
  - Token format validation
  - Case-insensitive Bearer scheme handling
  - Structured error messages

##### Examples
- `oauth2_auth_code_flow.rs` - Complete OAuth2.1 client flow demonstration
- `protected_resource_server.rs` - Server-side protected resource handling

##### Documentation
- Comprehensive README with quick-start guides (client and server)
- RFC compliance matrix (7636, 7591, 8707, 9728, 9449)
- Security best practices
- Complete code examples in documentation

---

#### turbomcp-dpop
**RFC 9449 Proof-of-Possession implementation with HSM support (already available in 2.0.5+)**

- Full RFC 9449 DPoP specification implementation
- RSA, ECDSA P-256, and PSS algorithm support
- Replay attack prevention with nonce tracking
- HSM integration (PKCS#11, YubiHSM)
- Redis-backed distributed nonce storage
- Constant-time comparison for timing attack protection

---

#### RFC Compliance Summary
- **RFC 7636**: PKCE (Proof Key for Public OAuth Clients) - ✅ Fully implemented
- **RFC 7591**: Dynamic Client Registration Protocol - ✅ Configuration types
- **RFC 8707**: Resource Indicators for OAuth 2.0 - ✅ Canonical URI validation
- **RFC 9728**: OAuth 2.0 Protected Resource Metadata - ✅ Full server implementation
- **RFC 9449**: DPoP (Proof-of-Possession) - ✅ Optional feature

#### Testing
- **turbomcp-auth**: 18 tests passing
- **turbomcp-dpop**: 21 tests passing
- **turbomcp-proxy**: 40+ integration tests (all 25 transport combinations)
- **Total**: 80+ comprehensive tests with 100% pass rate

#### Breaking Changes
- ✅ **Zero breaking changes** - fully backward compatible with 2.0.5

#### Migration Path
- See MIGRATION.md in turbomcp-auth and turbomcp-dpop for detailed upgrade guides
- Existing API unchanged; new features are purely additive


---

## [2.0.5] - 2025-10-24

### Fixed

- **Observability stderr output bug**: Fixed regression where observability logs were being written to stdout instead of stderr
  - Per MCP specification, stdout must be reserved exclusively for JSON-RPC protocol messages
  - Logs were corrupting the protocol stream when mixing with JSON-RPC responses
  - Root cause: `tracing_subscriber` fmt::layer() was missing explicit `.with_writer(std::io::stderr)` configuration
  - Now correctly outputs all observability logs to stderr
  - Added integration test in `examples/stdio_output_verification.rs` to prevent future regressions

### Added

- **Integration test**: `examples/stdio_output_verification.rs` demonstrates and validates stdout/stderr separation
- **Regression test**: Documentation test in observability module with verification instructions

## [2.0.4] - 2025-10-22

### Added

- **Explicit Transport Selection with `transports` Attribute**: New optional macro parameter for specifying which transports a server uses
  - Reduces generated code by only creating methods for specified transports
  - Eliminates cfg warnings on Nightly Rust when transports are specified
  - Supported values: `stdio`, `http`, `websocket`, `tcp`, `unix`
  - Example: `#[server(name = "my-server", version = "0.1.0", transports = ["stdio"])]`
  - Compile-time validation with helpful error messages
  - Fully backward compatible (omitting attribute generates all transports as before)

### Changed

- **Schema-Generation Now Unconditional**: Moved `schemars` from optional to always-enabled dependency
  - Schema generation is now available by default (required for MCP spec compliance)
  - Only affects build-time dependencies (zero runtime overhead)
  - Simplified mental model: users don't have to remember to enable schema-generation feature
  - Still works with `default-features = false` if needed

- **Macro Warnings Strategy**: Removed `#[allow(unexpected_cfgs)]` from generated code
  - Cfg warnings on Nightly Rust now provide actionable guidance
  - Guides users toward explicit transport specification
  - Cleaner design: warnings point to solutions rather than hiding issues
  - Stable Rust (1.89+) unaffected (no warnings by default)

### Fixed

- **Code Quality**: Removed anti-pattern of suppressing warnings in generated code
- **Schema Module**: Removed fallback implementations and unused cfg guards

### Technical Details

- Added transport validation in `attrs.rs`
- Conditional method generation in `bidirectional_wrapper.rs`
- Wire transport attribute through macro pipeline in `server.rs` and `compile_time_router.rs`
- Added comprehensive `examples/transports_demo.rs` showing all usage patterns

### Backward Compatibility

- ✅ Zero breaking changes
- ✅ All existing code continues to work
- ✅ Fully backward compatible with 2.0.3

## [2.0.3] - 2025-10-21

### Added

- **Configurable Concurrency Limits**: Semaphore-based concurrency is now configurable for production flexibility
  - **WebSocket Server**: `WebSocketServerConfig::max_concurrent_requests` (default: 100)
    - Configure via `WebSocketServerConfig { max_concurrent_requests: 200, .. }`
    - Limits concurrent client→server request handlers per connection
  - **Client**: `ClientCapabilities::max_concurrent_handlers` (default: 100)
    - Configure via `ClientBuilder::new().with_max_concurrent_handlers(200)`
    - Limits concurrent server→client request/notification handlers
  - **Tuning Guide**:
    - Low-resource systems: 50
    - Standard deployments: 100 (default)
    - High-performance: 200-500
    - Maximum recommended: 1000
  - **Benefits**: Production deployments can tune resource usage based on available memory/CPU

### Fixed

- **Macro-Generated Doc Test Failures**: Fixed compilation failures when users run `cargo test` on projects using the `#[server]` macro
  - **Issue**: Generated methods (`run_stdio()`, `run_tcp()`, `into_mcp_router()`, etc.) had doc examples marked as ````no_run`, which still compiles the code
  - **Root Cause**: Placeholder names like `MyServer` in examples attempted to compile in user projects, causing `cannot find value 'MyServer'` errors
  - **Solution**: Changed all macro-generated doc examples from ````no_run`/````rust,no_run` to ````rust,ignore`
  - **Files Modified**:
    - `crates/turbomcp-macros/src/bidirectional_wrapper.rs` (4 doc examples)
    - `crates/turbomcp-macros/src/compile_time_router.rs` (2 doc examples)
  - **Impact**: Users can now run `cargo test` without failures from turbomcp-generated documentation
  - **Details**: See `MACRO_DOC_TEST_FIX.md` for complete analysis

- **Task Lifecycle Management - Comprehensive Hardening**: Fixed critical "JoinHandle polled after completion" panics and implemented task lifecycle management across all transports
  - **Issue**: Spawned tasks without proper lifecycle management caused panics on clean shutdown and potential resource leaks
  - **Root Cause**: `tokio::spawn()` returned JoinHandles that were immediately dropped, leaving tasks orphaned
  - **Impact**: STDIO servers panicked on EOF, WebSocket/TCP/Client handlers could leak resources
  - **Scope**: Comprehensive fix across 4 major components
  
  #### Component 1: STDIO Transport (`turbomcp-server/src/runtime.rs`)
  - **Pattern**: JoinSet with graceful shutdown
  - **Changes**:
    - Added `use tokio::task::JoinSet` import
    - Refactored `run_stdio_bidirectional()` to track all spawned tasks in JoinSet
    - Implemented graceful shutdown with 5-second timeout and abort fallback
    - Added comprehensive unit tests (6 tests) and integration tests (9 tests)
  - **Result**: No more panics on clean EOF, all tasks properly cleaned up
  - **Tests**: `runtime::tests::*`, `stdio_lifecycle_test.rs`
  
  #### Component 2: WebSocket Server (`turbomcp-server/src/runtime/websocket.rs`)
  - **Pattern**: Semaphore for bounded concurrency (industry best practice)
  - **Changes**:
    - Added `use tokio::sync::Semaphore` import
    - Implemented semaphore-based concurrency control (configurable, default 100)
    - Per-request tasks use RAII pattern (permits auto-released on drop)
    - Main send/receive loops already properly tracked with tokio::select!
    - **NEW**: Added `max_concurrent_requests` field to `WebSocketServerConfig`
  - **Benefits**: Automatic backpressure, prevents resource exhaustion, simpler than JoinSet for short-lived tasks, **production configurable**
  - **Result**: Bounded concurrency, no resource leaks, production-ready
  
  #### Component 3: TCP Transport (`turbomcp-transport/src/tcp.rs`)
  - **Pattern**: JoinSet with shutdown signal + nested JoinSet for connections
  - **Changes**:
    - Added task tracking fields to `TcpTransport` struct
    - Implemented graceful shutdown in `disconnect()` method
    - Accept loop listens for shutdown signals via `tokio::select!`
    - Connection handlers tracked in nested JoinSet
  - **Result**: Clean shutdown of accept loop and all active connections
  - **Tests**: Existing TCP tests pass with new implementation
  
  #### Component 4: Client Handlers (`turbomcp-client/src/client/core.rs`)
  - **Pattern**: Semaphore for bounded concurrency (consistent with WebSocket)
  - **Changes**:
    - Added `handler_semaphore: Arc<Semaphore>` to `ClientInner` struct
    - Updated both constructors (`new()` and `with_capabilities()`)
    - Request and notification handlers acquire permits before processing
    - Automatic cleanup via RAII pattern
    - **NEW**: Added `max_concurrent_handlers` field to `ClientCapabilities`
    - **NEW**: Added `with_max_concurrent_handlers()` builder method
  - **Result**: Bounded concurrent request processing, prevents resource exhaustion, **production configurable**
  - **Tests**: All 72 client tests pass
  
  #### Architecture & Patterns
  - **Long-Running Infrastructure Tasks** → JoinSet + Shutdown Signal
    - Accept loops, keep-alive monitors, health checks
    - Graceful shutdown with timeout and abort fallback
    - Example: STDIO stdout writer, TCP accept loop
  - **Short-Lived Request Handlers** → Semaphore for Bounded Concurrency
    - HTTP/WebSocket/Client request handlers
    - Automatic backpressure and resource control
    - Example: WebSocket per-request spawns, client handlers
  - **Fire-and-Forget** → Explicitly Documented (rare, requires review)
    - Non-critical logging, metrics emission
    - Must be <100ms and truly non-critical
  
  #### Testing
  - **Unit Tests**: 6 new tests in `runtime::tests::*`
  - **Integration Tests**: 9 new tests in `stdio_lifecycle_test.rs`
  - **Regression Prevention**: Tests verify clean shutdown without panics
  - **All Existing Tests Pass**: No breaking changes
  
  #### Breaking Changes
  - **None** - All changes are internal implementation details
  - Public APIs unchanged
  - Backward compatible
  - Can be released as patch version (2.0.3)
  
  #### Performance Impact
  - **JoinSet Overhead**: ~16 bytes per task + Arc operations (negligible for infrastructure tasks)
  - **Semaphore Overhead**: Fixed memory, atomic operations (highly efficient)
  - **Shutdown Time**: +0-5 seconds for graceful cleanup (configurable timeout)
  - **Runtime Overhead**: None - tasks run identically
  
  #### Files Changed
  - `crates/turbomcp-server/src/runtime.rs` - STDIO JoinSet implementation
  - `crates/turbomcp-server/src/runtime/websocket.rs` - WebSocket semaphore implementation
  - `crates/turbomcp-transport/src/tcp.rs` - TCP JoinSet implementation
  - `crates/turbomcp-client/src/client/core.rs` - Client semaphore implementation
  - `crates/turbomcp-server/tests/stdio_lifecycle_test.rs` - New integration tests
  - `TASK_LIFECYCLE_GUIDELINES.md` - Developer guidelines
  - `TASK_LIFECYCLE_ANALYSIS.md` - Technical analysis
  - `TASK_LIFECYCLE_VISUAL.md` - Visual documentation
  
  #### Verification Steps
  ```bash
  # All tests pass
  cargo test --package turbomcp-server runtime::tests      # 6 tests ✅
  cargo test --package turbomcp-server stdio_lifecycle_test # 9 tests ✅  
  cargo test --package turbomcp-transport tcp              # 1 test ✅
  cargo test --package turbomcp-client                     # 72 tests ✅
  
  # Manual verification
  echo '{"jsonrpc":"2.0","method":"ping","id":1}' | cargo run --example stdio_server
  # Expected: Clean exit without panic ✅
  ```
  

## [2.0.2] - 2025-10-19

### Fixed

- **Resource Reading Broken**: Fixed critical bug where resources could be listed but not read
  - **Issue**: Resources were registered by method name but looked up by URI, causing "Resource not found" errors
  - **Root Cause**: `#[server]` macro registered resources using `resource_name` instead of `resource_uri_template` as the DashMap key
  - **Impact**: All `resources/read` requests failed with -32004 error even for valid resources
  - **Fix**: Changed registration in `turbomcp-macros/src/server.rs:436` to use URI as key
  - **Location**: `crates/turbomcp-macros/src/server.rs:436`
  - **Example**: `#[resource("stdio://help")]` now registers with key "stdio://help" not "help"
  - **Breaking Change**: No - this was a bug preventing correct MCP behavior
  - **Regression Test**: Added `test_resource_registration_lookup_by_uri` to prevent future regressions
  - **Reported By**: turbomcpstudio dogfood team via RESOURCE_READ_ISSUE.md
  - **Severity**: Critical - Completely broke resource reading functionality

## [2.0.1] - 2025-10-19

### Fixed

- **Resource Listing Metadata Loss**: Fixed critical bug where `Client::list_resources()` was discarding resource metadata
  - **Issue**: Method was returning only URIs (`Vec<String>`), throwing away all metadata from server
  - **Impact**: Broke applications like turbomcpstudio that needed resource names, descriptions, MIME types
  - **Root Cause**: Implementation was mapping `ListResourcesResult::resources` to just URIs instead of returning full `Resource` objects
  - **Fix**: Changed return type from `Vec<String>` to `Vec<Resource>` per MCP 2025-06-18 spec
  - **Breaking Change**: No - `Resource` type was already exported and clients can access `.uri` field
  - **Files Changed**:
    - `turbomcp-client/src/client/operations/resources.rs` - Core fix to return full Resource objects
    - `turbomcp-cli/src/executor.rs` - Updated to handle Resource objects
    - `turbomcp-client/src/lib.rs` - Updated documentation examples
    - `turbomcp/examples/comprehensive.rs` - Enhanced to display resource metadata
    - `turbomcp/examples/unix_client.rs` - Updated to use resource.uri field
  - **Reported By**: turbomcpstudio dogfood team
  - **Severity**: High - Breaks core resource functionality

## [2.0.0] - 2025-10-18

### Added

- **Rich Tool Descriptions with Metadata**: Enhanced `#[tool]` macro now supports comprehensive metadata fields
  - **New fields**: `description`, `usage`, `performance`, `related`, `examples`
  - **LLM Optimization**: All fields combined into pipe-delimited description for better decision-making
  - **Backward Compatible**: Simple string syntax still supported
  - **Impact**: Improved LLM understanding of when/why/how to use tools
  - **Example**: New `rich_tool_descriptions.rs` example demonstrating all metadata fields
  - **Commit**: `aae59f8`

- **MCP STDIO Transport Compliance Enhancements**: Comprehensive specification compliance with validation
  - **Strict Validation**: Embedded newlines (LF/CR/CRLF) detection and rejection
  - **Compliance Documentation**: Detailed checklist in module documentation
  - **Test Coverage**: Comprehensive test suite for newline validation scenarios
  - **Spec Clarification**: Literal newline bytes forbidden, escaped `\n` in JSON strings allowed
  - **Error Messages**: MCP-specific compliance context in validation errors
  - **Impact**: Prevents message framing issues in production environments
  - **Commit**: `c2b4032`

### Fixed

- **Publish Script**: Minor fixes to release automation
  - **Commit**: `0b6e6a3`

### Improved

- **Examples Documentation**: Updated to reflect rich tool descriptions example
  - **Updated**: Example count from 17 to 18 examples
  - **Added**: rich_tool_descriptions.rs to quick start commands and examples table
  - **Commit**: `6e3b211`

## [2.0.0-rc.3] - 2025-10-18

### Removed

- **Progress Reporting System**: Removed experimental progress reporting infrastructure
  - **Rationale**: Progress reporting was not part of MCP 2025-06-18 spec and added unnecessary complexity
  - **Files removed**: All progress-related handler references and test utilities
  - **Impact**: Cleaner codebase focused on MCP compliance
  - **Commits**: `046cfe8`, `01bfc26`, `5ed2049`, `efa927b`, `d3559ce`

### Added

- **Enhanced Tool Attributes with Rich Metadata**: Macro system now supports comprehensive tool metadata
  - **New attributes**: Support for more granular tool definition and configuration
  - **Impact**: Better tooling and IDE support for MCP server development
  - **Commit**: `723fb20`

- **Comprehensive Schema Builder Functions for Elicitation API**: New builder functions for elicitation schemas
  - **Purpose**: Simplify and standardize elicitation form creation
  - **Impact**: More ergonomic API for server-initiated forms
  - **Commit**: `a57dac2`

- **Comprehensive Audit Reports and Analysis Tools**: Documentation tools for codebase analysis
  - **Purpose**: Enhanced visibility into codebase structure and metrics
  - **Impact**: Better development tooling and auditing capabilities
  - **Commit**: `7a41a03`

### Changed

- **Simplified Feature Flags for WebSocket Functionality**: WebSocket feature gates now cleaner
  - **Impact**: Reduced feature flag complexity and interdependencies
  - **Commit**: `a15edc1`

- **Simplified HTTP Feature Compilation Guards**: Removed redundant conditional compilation
  - **Impact**: Cleaner feature gate logic
  - **Commit**: `20e2692`

- **Improved DPOP Module Implementation**: Cleaned up DPOP crate structure
  - **Impact**: Better maintainability and clearer code organization
  - **Commit**: `c17d2d4`

- **Minor Cleanup in Core Modules and Examples**: General codebase polish
  - **Commit**: `69e3089`

### Improved

- **Build Automation**: Makefile and build scripts enhanced for better CI/CD integration
  - **Changes**: Improved automation workflow and test execution
  - **Commits**: `c81f20d`, `0633b64`

- **Test Suite Modernization**: Comprehensive test improvements
  - **Impact**: Better test coverage and modernized testing patterns
  - **Commit**: `c8d4f0c`

- **Security Builder and Testing**: Enhanced transport security implementation
  - **Commit**: `412570f`

- **Documentation and Examples**: Updated root README and examples for clarity
  - **Commits**: `31f82e7`, `d0773db`, `8024198`

### Quality

- **Added #[must_use] Attributes**: Compiler hints to prevent accidental discarding of important values
  - **Impact**: Better compiler feedback for common mistakes
  - **Commit**: `3dd833f`

## [2.0.0-rc.2] - 2025-10-16

### 🎯 **MAJOR FEATURES**

#### Architectural Unification - ALL Transports Now MCP Compliant
- **CRITICAL FIX**: Unified transport runtime implementations to eliminate duplication and protocol drift
  - ✅ **Single Source of Truth**: All transports (STDIO/TCP/Unix/HTTP/WebSocket) now use `turbomcp-server` runtime
  - ✅ **MCP 2025-06-18 Compliance**: Complete compliance across ALL transport types
  - ✅ **Zero Duplication**: Removed ~2,200 lines of duplicate code
  - **Impact**: Eliminated potential for implementation drift between macro and ServerBuilder patterns

#### HTTP & WebSocket Bidirectional Support via ServerBuilder
- ✅ **HTTP/SSE Bidirectional**: Full support for elicitation, sampling, roots, ping
- ✅ **WebSocket Bidirectional**: Complete bidirectional support matching macro pattern
- **Implementation**: Factory patterns with per-connection/per-session dispatchers
- **Result**: ✅ **ALL transports now fully MCP-compliant via ServerBuilder**

#### Critical Bug Fixes

**Sampling Request ID Correlation (CRITICAL)** - Breaking Change for 2.0
- **Problem**: Clients couldn't correlate sampling request rejections with server requests
  - Handler trait did NOT receive JSON-RPC `request_id`
  - Clients forced to generate their own UUIDs
  - User rejections sent with WRONG ID
- **Solution**: Added `request_id: String` parameter to handler traits
  - ✅ Client-side: `SamplingHandler::handle_create_message(request_id, request)`
  - ✅ Server-side: `SamplingHandler::handle(request_id, request)`
  - ✅ User rejections now complete immediately (< 100ms, not 60s)
- **Breaking Change**: All `SamplingHandler` implementations MUST add `request_id` parameter
- **Justification**: Pre-release critical bug fix enforcing MCP JSON-RPC 2.0 compliance

**WebSocket Deadlock (CRITICAL - P0)**
- **Problem**: Sampling/elicitation requests timed out after 60 seconds (response time: 60s)
- **Circular Deadlock**: receive_loop waits for handler → handler waits for response → response waits for receive_loop
- **Solution**: Spawn request handlers in separate tokio tasks to keep receive_loop non-blocking
- **Result**: Response time: 60s → 0ms (instant)

**HTTP Session ID Generation**
- **Problem**: Server was rejecting SSE connections without session ID (400 Bad Request)
- **Solution**: Server now generates session ID and sends to client (per MCP spec)
- **Impact**: HTTP/SSE sampling, elicitation, roots, ping operations now work correctly

### 🏗️ **ARCHITECTURAL CHANGES**

- **Removed Duplicate Runtimes** (~2,200 lines):
  - ❌ `crates/turbomcp/src/runtime/stdio_bidirectional.rs` (484 lines)
  - ❌ `crates/turbomcp/src/runtime/http_bidirectional.rs` (19KB)
  - ❌ `crates/turbomcp/src/runtime/websocket_server.rs` (726 lines)
  - ✅ **Replaced with**: Re-exports from canonical `turbomcp-server/src/runtime/`

- **Added Missing `Clone` Trait Bounds** to Handler Types
  - Enables concurrent handler execution in tokio tasks
  - Required for proper async spawning pattern

- **Unified ServerBuilder Pattern**:
  - Macro-generated code now uses `create_server()` → ServerBuilder → canonical runtime
  - Single implementation path for all transport types

### ✨ **NEW FEATURES**

- **Release Management Infrastructure**:
  - `scripts/check-versions.sh` - Validates version consistency (224 lines)
  - `scripts/update-versions.sh` - Safe version updates with confirmation (181 lines)
  - `scripts/publish.sh` - Dependency-ordered publishing (203 lines)
  - Enhanced `scripts/prepare-release.sh` - Improved validation workflow

- **Feature Combination Testing**:
  - `scripts/test-feature-combinations.sh` - Tests 10 critical feature combinations
  - Prevents feature gate leakage and compatibility issues

- **HTTP Transport Support**: Re-enabled HTTP client exports
  - Added `VERSION` and `CRATE_NAME` constants to turbomcp-client
  - Re-exported `StreamableHttpClientTransport`, `RetryPolicy`, `StreamableHttpClientConfig`

### 🔧 **IMPROVEMENTS**

- **Error Code Preservation**: Protocol errors now properly preserved through server layer
  - Error codes like `-1` (user rejection) maintained instead of converting to `-32603`
  - Added `ServerError::Protocol` variant
  - Proper error propagation: client → server → calling client

- **Error Messages**: JSON-RPC error codes now semantically correct in all scenarios
  - User rejection: `-1` (not `-32603`)
  - Not found: `-32004` (not `-32603`)
  - Authentication: `-32008` (not `-32603`)

- **Feature Compatibility**: Various Cargo.toml and module updates for better feature gate isolation
  - Updated feature dependencies across all crates
  - Improved runtime module feature handling
  - Better server capabilities and error handling with features

- **Documentation**: Enhanced across all crates
  - Added feature requirement docs to generated transport methods
  - Simplified main README with focused architecture section
  - Improved benchmark and demo documentation
  - Standardized crate-level documentation

- **Debug Implementation**: Added missing `Debug` derive to `WebSocketServerDispatcher`

### 📊 **BUILD STATUS**

- ✅ All 1,165 tests pass
- ✅ Zero regressions
- ✅ Full MCP 2025-06-18 compliance verified across all transports

## [2.0.0-rc.1] - 2025-10-11

### 🐛 **BUG FIXES**

#### TransportDispatcher Clone Implementation (Critical)
- **FIXED**: Manual `Clone` implementation for `TransportDispatcher<T>` removing unnecessary `T: Clone` bound
- **IMPACT**: TCP and Unix Socket transports now compile correctly
- **ROOT CAUSE**: `#[derive(Clone)]` incorrectly required `T: Clone` when only `Arc<T>` needed cloning
- **SOLUTION**: Manual implementation clones `Arc<T>` without requiring `T: Clone`
- **LOCATION**: `crates/turbomcp-server/src/runtime.rs:395-406`

#### SSE Test Conditional Compilation
- **FIXED**: SSE test functions now correctly handle `#[cfg(feature = "auth")]` conditional compilation
- **IMPACT**: Tests compile with and without `auth` feature enabled
- **LOCATION**: `crates/turbomcp/src/sse_server.rs:615,631,656`

#### TCP Client Example Error Handling
- **FIXED**: Address parsing in TCP client example using `.expect()` instead of `?`
- **IMPACT**: Example compiles without custom error type conversions
- **LOCATION**: `crates/turbomcp/examples/tcp_client.rs:28-29`

#### TCP/Unix Client Example Imports and Feature Gates
- **FIXED**: Import transport types directly from `turbomcp_transport`
- **FIXED**: Added `required-features` declarations for TCP/Unix examples
- **ROOT CAUSE**: Examples compiled without features, `turbomcp::prelude` guards exports with `#[cfg(feature)]`
- **SOLUTION 1**: Import directly from `turbomcp_transport` (always available)
- **SOLUTION 2**: Add `required-features` to skip examples when features disabled
- **IMPACT**: Examples only compile when features enabled, preventing feature mismatch errors
- **LOCATION**: `crates/turbomcp/examples/{tcp_client.rs:16-17, unix_client.rs:17-18}`, `Cargo.toml:157-172`

### 📚 **DOCUMENTATION IMPROVEMENTS**

#### Transport Protocol Clarification
- **UPDATED**: Main README to distinguish MCP standard transports from custom extensions
- **CLARIFIED**: STDIO and HTTP/SSE are MCP 2025-06-18 standard transports
- **CLARIFIED**: TCP, Unix Socket, and WebSocket are MCP-compliant custom extensions
- **UPDATED**: Transport README with protocol compliance section
- **UPDATED**: Architecture diagram showing transport categorization

### ✅ **QUALITY ASSURANCE**

**Build Verification**:
- ✅ All features build successfully (`--all-features`)
- ✅ TCP transport builds successfully (`--features tcp`)
- ✅ Unix Socket transport builds successfully (`--features unix`)
- ✅ All examples compile cleanly

**Test Results**:
- ✅ 153 tests passed, 0 failed
- ✅ Zero clippy warnings with `-D warnings`
- ✅ All code formatted correctly

**MCP Compliance**:
- ✅ Full MCP 2025-06-18 specification compliance verified
- ✅ All standard transports (stdio, HTTP/SSE) compliant
- ✅ Custom transports preserve JSON-RPC and lifecycle requirements

## [2.0.0-rc] - 2025-10-09

### 🌟 **RELEASE HIGHLIGHTS**

**TurboMCP 2.0.0 represents a complete architectural overhaul focused on clean minimal core + progressive enhancement.**

**Key Achievements**:
- ✅ **Progressive Enhancement**: Minimal by default (stdio only), opt-in features for advanced needs
- ✅ **Zero Technical Debt**: No warnings, no TODOs, no FIXMEs
- ✅ **Security**: 1 mitigated vulnerability, 1 compile-time warning only
- ✅ **Clean Architecture**: RBAC removed (application-layer concern)
- ✅ **Latest Toolchain**: Rust 1.90.0 + 62 dependency updates
- ✅ **Production Ready**: All examples compile, all tests pass, strict clippy compliance

### 🎯 **BREAKING CHANGES**

#### RBAC Removal - Architectural Improvement
- **REMOVED**: RBAC/authorization feature from protocol layer
- **RATIONALE**: Authorization is an application-layer concern, not protocol-layer
- **IMPACT**: Cleaner separation of concerns, follows industry best practices
- **MIGRATION**: Implement authorization in your application layer (see `RBAC-REMOVAL-SUMMARY.md`)
- **BENEFIT**: Eliminated `casbin` dependency and `instant` unmaintained warning
- **SECURITY**: Reduced attack surface, removed unmaintained runtime dependency

#### SharedClient Removal - Architectural Improvement
- **REMOVED**: `SharedClient` wrapper (superseded by directly cloneable `Client<T>`)
- **RATIONALE**: `Client<T>` is now Arc-wrapped internally, making SharedClient redundant
- **IMPACT**: Simpler API with no wrapper needed for concurrent access
- **MIGRATION**: Replace `SharedClient::new(client)` with direct `client.clone()`
- **BENEFIT**: Reduced API surface, cleaner concurrent patterns following Axum/Tower standard
- **NOTE**: `SharedTransport` remains available for sharing transports across multiple clients

#### Default Feature Changes
- **BREAKING**: Default features changed to `["stdio"]` (minimal by default)
- **RATIONALE**: Progressive enhancement - users opt-in to features they need
- **MIGRATION**: Enable features explicitly: `turbomcp = { version = "2.0.0-rc", features = ["full"] }`

### 🏗️ **MAJOR REFACTORING: Clean Minimal Core**

#### New Crate Architecture (10 Total Crates)
- **NEW**: `turbomcp-auth` - OAuth 2.1 authentication (optional, 1,824 LOC)
- **NEW**: `turbomcp-dpop` - DPoP RFC 9449 implementation (optional, 7,160 LOC)
- **MODULAR**: Independent crates for protocol, transport, server, and client
- **PROGRESSIVE**: Features are opt-in via feature flags
- **CORE**: Context module decomposed from monolithic 2,046-line file into 8 focused modules:
  - `capabilities.rs` - Capability trait definitions
  - `client.rs` - Client session and identification
  - `completion.rs` - Completion context handling
  - `elicitation.rs` - Interactive form handling
  - `ping.rs` - Health check contexts
  - `request.rs` - Core request/response context
  - `server_initiated.rs` - Server-initiated communication
  - `templates.rs` - Resource template contexts
- **PROTOCOL**: Types module decomposed from monolithic 2,888-line file into 12 focused modules:
  - Individual modules for capabilities, completion, content, core, domain, elicitation, initialization, logging, ping, prompts, requests, resources, roots, sampling, and tools
- **IMPROVED**: Enhanced code maintainability with zero breaking changes to public API

### ⚡ **PERFORMANCE OPTIMIZATIONS**
- **ENHANCED**: Zero-copy message processing with extensive `bytes::Bytes` integration
- **NEW**: Advanced `ZeroCopyMessage` type for ultra-high throughput scenarios
- **OPTIMIZED**: Message processing with lazy deserialization and minimal allocations
- **IMPROVED**: SIMD-accelerated JSON processing with `sonic-rs` and `simd-json`

### 🔐 **SECURITY ENHANCEMENTS**
- **REMOVED**: RBAC feature eliminated `instant` unmaintained dependency (RUSTSEC-2024-0384)
- **IMPROVED**: Dependency cleanup with 13 fewer dependencies (-2.2%)
- **AUDIT**: Only 1 known vulnerability (RSA timing - mitigated by P-256 recommendation)
- **AUDIT**: Only 1 unmaintained warning (paste - compile-time only, zero runtime risk)
- **NEW**: Security validation module in `turbomcp-core` with path security utilities
- **ADDED**: `validate_path()`, `validate_path_within()`, `validate_file_extension()` functions
- **INTEGRATED**: Security features from dissolved security crate into core framework
- **DOCUMENTED**: P-256 recommended as default DPoP algorithm (not affected by RSA timing attack)

### 🛠️ **API IMPROVEMENTS**
- **IMPROVED**: Enhanced registry system with handler statistics and analytics
- **ADDED**: `EnhancedRegistry` with performance tracking
- **ENHANCED**: Session management with improved analytics and cleanup
- **REFINED**: Error handling with comprehensive context preservation


### 🔧 **INTERNAL IMPROVEMENTS**
- **CLEANED**: Removed obsolete tests and legacy code
- **ENHANCED**: Test suite with comprehensive coverage of new modules
- **IMPROVED**: Build system and CI/CD pipeline optimizations
- **MAINTAINED**: Zero clippy warnings and consistent formatting

### 🔨 **TOOLCHAIN & DEPENDENCY UPDATES**
- **UPDATED**: Rust toolchain from 1.89.0 → 1.90.0
- **UPDATED**: 62 dependencies to latest compatible versions:
  - `axum`: 0.8.4 → 0.8.6
  - `tokio-tungstenite`: 0.26.2 → 0.28.0
  - `redis`: 0.32.5 → 0.32.7
  - `serde`: 1.0.226 → 1.0.228
  - `thiserror`: 2.0.16 → 2.0.17
  - And 57 more transitive updates
- **ADDED**: `futures` dependency to `turbomcp-dpop` (previously missing)

### 🐛 **BUG FIXES & CODE QUALITY**
- **FIXED**: Documentation warning in `zero_copy.rs` (added missing doc comment)
- **FIXED**: Feature gate naming consistency (`dpop-redis` → `redis-storage`, `dpop-test-utils` → `test-utils`)
- **FIXED**: Removed unused middleware import in `turbomcp/router.rs`
- **FIXED**: Removed unused `McpResult` import in `turbomcp/transport.rs`
- **FIXED**: Removed unused `RateLimitConfig` import in `turbomcp-server/core.rs`
- **FIXED**: Clippy warnings (empty line after doc comments, manual is_multiple_of)
- **RESULT**: Zero compiler warnings, zero clippy warnings with `-D warnings`

### 🛡️ **BACKWARD COMPATIBILITY**
- **BREAKING**: RBAC feature removed (see migration notes below)
- **BREAKING**: Default features changed to minimal (`["stdio"]`)
- **COMPATIBLE**: Existing auth, rate-limiting, validation features unchanged
- **PROTOCOL**: Maintains complete MCP 2024-11-05 specification compliance

### 📦 **MIGRATION NOTES**

#### RBAC Removal (Breaking Change)
If you were using the RBAC feature:
```toml
# OLD (no longer works)
turbomcp-server = { version = "2.0.0-rc", features = ["rbac"] }

# NEW (implement in your application)
# See RBAC-REMOVAL-SUMMARY.md for migration patterns
```
- **Why**: Authorization is application-layer concern, not protocol-layer
- **How**: Implement RBAC in your application using JWT claims or external policy engine
- **Examples**: See `RBAC-REMOVAL-SUMMARY.md` for complete migration guide

#### Default Features
```toml
# OLD (1.x - everything enabled)
turbomcp = "1.x"  # Had all features by default

# NEW (2.0 - minimal by default)
turbomcp = { version = "2.0.0-rc", features = ["full"] }  # Opt-in to features
```

#### Crate Consolidation
- `turbomcp_dpop::*` → `turbomcp::auth::dpop::*`
- Security utilities now in `turbomcp_core::security`

#### Feature Gate Names
- `dpop-redis` → `redis-storage`
- `dpop-test-utils` → `test-utils`

See `MIGRATION.md` for complete upgrade guide.

### 📊 **METRICS & QUALITY**

**Codebase Quality**:
- ✅ Compiler warnings: **0**
- ✅ Clippy warnings (with `-D warnings`): **0**
- ✅ Technical debt markers (TODO/FIXME): **0**
- ✅ All examples compile: **Yes**
- ✅ All tests pass: **Yes**

**Security Posture**:
- 🔒 Known vulnerabilities: **1 (mitigated)**
  - RSA timing sidechannel: Use P-256 instead (recommended in docs)
- ⚠️ Unmaintained dependencies: **1 (informational only)**
  - paste v1.0.15: Compile-time proc macro only, zero runtime risk, HSM feature only
- ✅ Security improvements: Removed `instant` unmaintained runtime dependency

**Dependency Management**:
- 📦 Feature-gated dependencies: Pay only for what you use
- 📉 Cleanup: **-13 dependencies** (-2.2% from 1.x)

**Release Status**: 🟢 **PRODUCTION READY**

## [1.1.0] - 2025-09-24

### 🔐 **NEW MAJOR FEATURE: RFC 9449 DPoP Security Suite**
- **ADDED**: Complete RFC 9449 Demonstration of Proof-of-Possession (DPoP) implementation
- **NEW**: `turbomcp-dpop` crate with OAuth 2.0 security enhancements
- **SECURITY**: Cryptographic binding of access tokens to client keys preventing token theft
- **ENTERPRISE**: Multi-store support (Memory, Redis, HSM) for different security requirements
- **ALGORITHMS**: ES256, RS256 support with automatic key rotation policies
- **HSM**: YubiHSM2 and PKCS#11 integration for enhanced security

### 🏗️ **NEW MAJOR FEATURE: Type-State Capability Builders**
- **REVOLUTIONARY**: Const-generic type-state builders with compile-time validation
- **SAFETY**: Impossible capability configurations are unrepresentable in type system
- **PERFORMANCE**: Zero-cost abstractions - all validation at compile time
- **DEVELOPER EXPERIENCE**: Compile-time errors prevent runtime capability misconfigurations
- **TURBOMCP EXCLUSIVE**: Advanced features like SIMD optimization hints and enterprise security
- **CONVENIENCE**: Pre-configured builders for common patterns (full-featured, minimal, sampling-focused)

### ⚡ **PERFORMANCE & QUALITY IMPROVEMENTS**
- **MODERNIZED**: All benchmarks updated to use `std::hint::black_box` (eliminated deprecation warnings)
- **ENHANCED**: Redis AsyncIter with `safe_iterators` feature for safer iteration
- **IMPROVED**: WebSocket transport compatibility with tokio-tungstenite v0.27.0
- **OPTIMIZED**: Message::Text API usage for improved performance
- **FIXED**: All doctest compilation errors and import issues

### 📊 **DEPENDENCY & SECURITY UPDATES**
- **UPDATED**: All workspace dependencies to latest stable versions
- **SECURITY**: Eliminated all deprecated API usage across the codebase
- **COMPATIBILITY**: Enhanced WebSocket examples with real-time bidirectional communication
- **QUALITY**: Comprehensive test suite improvements and validation

### 🛡️ **BACKWARD COMPATIBILITY**
- **GUARANTEED**: 100% backward compatibility with all v1.0.x applications
- **ZERO BREAKING CHANGES**: All existing code continues to work unchanged
- **MIGRATION**: Optional upgrade path to new type-safe builders
- **PROTOCOL**: Maintains complete MCP 2025-06-18 specification compliance

### 📚 **DOCUMENTATION & EXAMPLES**
- **NEW**: Comprehensive DPoP integration guide with production examples
- **NEW**: Interactive type-state builder demonstration (`examples/type_state_builders_demo.rs`)
- **ENHANCED**: API documentation with advanced usage patterns
- **IMPROVED**: WebSocket transport examples with real-world patterns

## [1.0.13] - Never released

### 🔒 **SECURITY HARDENING - ZERO VULNERABILITIES ACHIEVED**
- **ELIMINATED**: RSA Marvin Attack vulnerability (`RUSTSEC-2023-0071`) through strategic `sqlx` removal
- **ELIMINATED**: Unmaintained `paste` crate vulnerability (`RUSTSEC-2024-0436`) via `rmp-serde` → `msgpacker` migration
- **IMPLEMENTED**: Comprehensive `cargo-deny` security policy with MIT-compatible license restrictions
- **OPTIMIZED**: Dependency security surface with strategic removal of vulnerable dependency trees

### ⚡ **COMPREHENSIVE BENCHMARKING INFRASTRUCTURE**
- **NEW**: Enterprise-grade criterion benchmarking with automated regression detection (5% threshold)
- **NEW**: Cross-platform performance validation (Ubuntu, Windows, macOS) with GitHub Actions integration
- **NEW**: Historical performance tracking with git commit correlation and baseline management
- **ACHIEVED**: Performance targets - <1ms tool execution, >100k messages/sec, <1KB overhead per request
- **ADDED**: Comprehensive benchmark coverage across all critical paths (core, framework, end-to-end)

### 🚀 **ENHANCED CLIENT LIBRARY**
- **ENHANCED**: Advanced LLM backend support with production-grade Anthropic and OpenAI implementations
- **NEW**: Interactive elicitation client with real-time user input capabilities
- **IMPROVED**: Comprehensive conversation context management and error handling
- **OPTIMIZED**: HTTP client configuration with proper timeouts and user agent versioning

### 🏗️ **CORE INFRASTRUCTURE IMPROVEMENTS**
- **ENHANCED**: MessagePack serialization with `msgpacker` integration (temporary test workaround in place)
- **IMPROVED**: Macro system with better compile-time routing and automatic discovery
- **OPTIMIZED**: Message processing with enhanced format detection and validation

### 📊 **QUALITY ASSURANCE**
- **FIXED**: Test suite timeout issues through optimized compilation and execution
- **ENHANCED**: Comprehensive message testing with edge cases and boundary validation
- **IMPROVED**: Error handling and debugging capabilities across all crates
- **SYNCHRONIZED**: All crate versions to 1.0.13 with updated documentation

### 🛠️ **DEVELOPER EXPERIENCE**
- **NEW**: `scripts/run_benchmarks.sh` automation with multiple execution modes
- **ENHANCED**: Documentation with comprehensive benchmarking guide and production examples
- **IMPROVED**: Build system performance and caching optimizations
- **ADDED**: Performance monitoring and regression detection in CI/CD pipeline

## [1.0.10] - 2025-09-21

### 🚨 **CRITICAL MCP 2025-06-18 COMPLIANCE FIX**
- **SharedClient Protocol Compliance**: Fixed critical gap where SharedClient was missing key MCP protocol methods
  - ✅ **Added `complete()`**: Argument completion support (completion/complete) for IDE-like experiences
  - ✅ **Added `list_roots()`**: Filesystem roots listing (roots/list) for boundary understanding
  - ✅ **Added elicitation handlers**: Server-initiated user information requests (elicitation/create)
  - ✅ **Added bidirectional handlers**: Log and resource update handler registration
  - ✅ **Added handler query methods**: `has_*_handler()` methods for capability checking
- **Full MCP 2025-06-18 Compliance**: SharedClient now provides complete protocol compliance matching regular Client
- **Zero Breaking Changes**: All additions are purely additive maintaining full backward compatibility
- **Enhanced Documentation**: Updated README to reflect complete protocol support and capabilities

### 🔧 **Quality Improvements**
- **Perfect Thread Safety**: All new SharedClient methods maintain zero-overhead Arc/Mutex abstractions
- **Consistent API Surface**: All methods use identical signatures to regular Client for drop-in replacement
- **Complete Doctest Coverage**: All new methods include comprehensive examples and usage patterns
- **Type Safety**: Maintains compile-time guarantees and proper error handling throughout

### 📋 **Post-Release Audit Results**
This release addresses compliance gaps identified during comprehensive MCP 2025-06-18 specification audit:
- ✅ **Specification Compliance**: 100% compliant with MCP 2025-06-18 including latest elicitation features
- ✅ **Transport Support**: All 5 transport protocols support complete MCP feature set
- ✅ **Server Implementation**: Full server-side MCP method coverage verified
- ✅ **Test Coverage**: All new functionality tested with comprehensive test suite

## [1.0.9] - 2025-09-21

### 🔄 Shared Wrapper System (MAJOR FEATURE)
- **Thread-Safe Concurrency Abstractions**: Complete shared wrapper system addressing Arc/Mutex complexity feedback
  - ✅ **SharedClient**: Thread-safe client wrapper enabling concurrent MCP operations
  - ✅ **SharedTransport**: Multi-client transport sharing with automatic connection management
  - ✅ **SharedServer**: Server wrapper with safe consumption pattern for management scenarios
  - ✅ **Generic Shareable Pattern**: Reusable trait-based abstraction for all shared wrappers
- **Zero Overhead Abstractions**:
  - ✅ **Same Performance**: Identical runtime performance to direct Arc/Mutex usage
  - ✅ **Hidden Complexity**: Encapsulates synchronization primitives behind ergonomic APIs
  - ✅ **MCP Protocol Compliant**: Maintains all MCP semantics in shared contexts
  - ✅ **Drop-in Replacement**: Works with existing code without breaking changes
- **Production-Ready Patterns**:
  - ✅ **Consumption Safety**: ConsumableShared<T> prevents multiple consumption of server-like objects
  - ✅ **Library Integration**: Seamless integration with external libraries requiring Arc<Mutex<Client>>
  - ✅ **Concurrent Access**: Multiple tasks can safely access clients and transports simultaneously
  - ✅ **Resource Management**: Proper cleanup and lifecycle management in multi-threaded scenarios

### 🚀 Enhanced Concurrency Support
- **Concurrent Operation Examples**:
  - Multiple threads calling tools simultaneously through SharedClient
  - Transport sharing between multiple client instances
  - Management dashboard integration with SharedServer consumption
  - Complex multi-client architectures with single transport
- **Developer Experience Improvements**:
  - ✅ **Ergonomic APIs**: Simple `.clone()` operations instead of complex Arc/Mutex patterns
  - ✅ **Type Safety**: Compile-time guarantees preventing common concurrency mistakes
  - ✅ **Clear Documentation**: Comprehensive examples and usage patterns in all crate READMEs
  - ✅ **Seamless Migration**: Existing code continues working; shared wrappers are additive

### 📚 Documentation Excellence
- **Comprehensive Documentation Updates**:
  - ✅ **All Crate READMEs Updated**: SharedClient, SharedTransport, SharedServer sections added
  - ✅ **Usage Examples**: Detailed examples showing concurrent patterns and integration
  - ✅ **Architecture Guidance**: Clear guidance on when and how to use shared wrappers
  - ✅ **Build Status Fix**: Consistent GitHub Actions badge format across all READMEs
- **Generic Pattern Documentation**:
  - ✅ **Shareable Trait**: Complete documentation of the reusable abstraction pattern
  - ✅ **Implementation Examples**: Both Shared<T> and ConsumableShared<T> patterns documented
  - ✅ **Best Practices**: Guidelines for implementing custom shared wrappers

### 🔧 Quality & Maintenance
- **Version Consistency**: Updated all crate versions to 1.0.9 with proper internal dependency alignment
- **Code Quality**: Maintained zero clippy warnings and perfect formatting standards
- **Test Coverage**: All unit tests (392 tests) passing across all crates
- **Build System**: Consistent build status reporting across all documentation

## [1.0.8] - 2025-09-21

### 🔐 OAuth 2.1 MCP Compliance (MAJOR FEATURE)
- **Complete OAuth 2.1 Implementation**:
  - ✅ **RFC 8707 Resource Indicators**: MCP resource URI binding for token scoping
  - ✅ **RFC 9728 Protected Resource Metadata**: Discovery and validation endpoints
  - ✅ **RFC 7591 Dynamic Client Registration**: Runtime client configuration
  - ✅ **PKCE Support**: Enhanced security with Proof Key for Code Exchange
  - ✅ **Multi-Provider Support**: Google, GitHub, Microsoft OAuth 2.0 integration
- **Security Hardening**:
  - ✅ **Redirect URI Validation**: Prevents open redirect attacks
  - ✅ **Domain Whitelisting**: Environment-based host validation
  - ✅ **Attack Vector Prevention**: Protection against injection and traversal attacks
  - ✅ **Production Security**: Comprehensive security level configuration
- **MCP-Specific Features**:
  - ✅ **Resource Registry**: MCP resource metadata with RFC 9728 compliance
  - ✅ **Bearer Token Methods**: Multiple authentication methods support
  - ✅ **Auto Resource Indicators**: Automatic MCP resource URI detection
  - ✅ **Security Levels**: Standard, Enhanced, Maximum security configurations

### 🚀 MCP STDIO Protocol Compliance
- **Logging Compliance**: Fixed demo application to output ONLY JSON-RPC messages
  - ✅ **Zero Stdout Pollution**: No logging, banners, or debug output on stdout
  - ✅ **Pure Protocol Communication**: MCP STDIO transport compliant
  - ✅ **Clean Demo Application**: Production-ready MCP server demonstration

### 🧹 Code Quality & Maintenance (MAJOR CLEANUP)
- **Zero-Tolerance Quality Standards Achieved**:
  - ✅ **100% Clippy Clean**: Fixed all clippy warnings with `-D warnings` across entire workspace
  - ✅ **Perfect Formatting**: All code consistently formatted with `cargo fmt`
  - ✅ **All Tests Passing**: Complete test suite (800+ tests) running without issues
  - ✅ **Modern Rust Patterns**: Converted all nested if statements to use let chains
  - ✅ **Memory Management**: Removed unnecessary explicit `drop()` calls for better clarity

### 🗂️ Project Cleanup & Organization
- **Removed Vestigial Files**:
  - Cleaned up 7 `.disabled` example files that were no longer needed
  - Removed: `transport_*_client.rs.disabled` and `transport_*_server.rs.disabled` files
  - Eliminated legacy code artifacts from development phase
- **Documentation Overhaul**:
  - **Updated Examples README**: Complete rewrite with accurate current example inventory
  - **35 Production-Ready Examples**: All examples documented and categorized properly
  - **Clear Learning Path**: Progression from beginner to advanced with numbered tutorials
  - **Transport Coverage**: Complete coverage of all 5 transport types (STDIO, TCP, HTTP/SSE, WebSocket, Unix)

### 🛠️ Technical Improvements
- **Collapsible If Statement Fixes**: 8+ instances converted to modern let chains pattern
  - `websocket_client.rs`: 2 collapsible if statements fixed
  - `transport_websocket_client.rs`: 6 collapsible if statements fixed
  - `unix_socket_client.rs`: 1 collapsible if statement fixed
- **Drop Non-Drop Warnings**: Fixed unnecessary explicit drops in test files
  - `real_end_to_end_working_examples.rs`: Removed 2 explicit drop calls for tokio WriteHalf types
- **Unix Transport Test Fixes**: Updated test expectations to match actual implementation
  - Fixed capabilities test to expect 1MB (not 64MB) message size limit
  - Updated error message expectations for disconnected transport scenarios

### 📚 Documentation Standards
- **Example Categories**: Clear organization by transport type, complexity, and use case
- **Quality Guarantees**: All examples follow high standards
- **Learning Progression**: 11 numbered tutorial examples from basic to advanced
- **Transport Comparison**: Legacy vs. current transport example organization
- **35 Total Examples**: Complete inventory with proper categorization

### 🔧 Development Experience
- **Make Test Integration**: Full compatibility with project's `make test` command
- **CI/CD Ready**: All quality checks pass automated testing pipeline
- **Zero Technical Debt**: Eliminated all placeholder code and TODOs from examples
- **Consistent Standards**: Unified code style and documentation across all examples

### 🏆 Quality Metrics Achieved
- **Clippy**: Zero warnings with strict `-D warnings` enforcement
- **Formatting**: 100% consistent code formatting across 35 examples
- **Tests**: All integration and unit tests passing
- **Documentation**: Complete and accurate example documentation
- **Examples**: 35 fully-functional examples

## [1.0.6] - 2025-09-10

### 🔌 Enterprise Plugin System (NEW)
- **Complete Plugin Architecture**: Production-ready middleware system for Client
  - `ClientPlugin` trait for custom plugin development
  - `PluginRegistry` for managing plugin lifecycle
  - `RequestContext` and `ResponseContext` for plugin state
  - Before/after request hooks for all 13 MCP protocol methods
- **Built-in Enterprise Plugins**:
  - **RetryPlugin**: Automatic retry with exponential backoff
  - **CachePlugin**: TTL-based response caching for performance
  - **MetricsPlugin**: Request/response metrics collection
- **Plugin Features**:
  - Zero-overhead when not in use
  - Transparent operation - no code changes needed
  - Composable - stack multiple plugins
  - Async-first design throughout
- **ClientBuilder Enhancement**: Fluent API for plugin registration
  ```rust
  ClientBuilder::new()
      .with_plugin(Arc::new(RetryPlugin::new(config)))
      .with_plugin(Arc::new(CachePlugin::new(config)))
      .build(transport)
  ```

### 🛠️ API Improvements
- **Plugin Management Methods** on Client:
  - `register_plugin()` - Add plugins at runtime
  - `has_plugin()` - Check if plugin is registered
  - `get_plugin()` - Access specific plugin instance
  - `initialize_plugins()` - Initialize all plugins
  - `shutdown_plugins()` - Clean shutdown of plugins
- **Execute with Plugins**: Internal helper for middleware execution
  - Automatic plugin pipeline for all protocol calls
  - Request/response modification support
  - Error propagation through middleware chain

### 📚 Documentation & Examples
- **New Plugin Examples**:
  - Complete plugin implementation examples in `plugins/examples.rs`
  - Shows retry logic, caching, and metrics collection
  - Demonstrates custom plugin development

### 🔧 Technical Improvements
- **Zero-Tolerance Production Standards**: 
  - Removed all TODO comments from plugin system
  - Complete implementation of all plugin features
  - No placeholders or incomplete code
- **Error Handling**: Better error messages for plugin failures
- **Performance**: Plugin system adds <2% overhead when active

### 🐛 Bug Fixes
- Fixed clippy warnings about unnecessary borrows
- Fixed formatting inconsistencies in plugin code
- Updated all test assertions for new version

## [1.0.5] - 2025-09-09

### 🎯 Major Examples Overhaul
- **Reduced from 41 to 12 focused examples** (70% reduction)
- Created clear learning progression from basics to production
- Added comprehensive EXAMPLES_GUIDE.md with learning path
- New `06_architecture_patterns.rs` showing builder vs macro equivalence
- New `06b_architecture_client.rs` separate client for testing both patterns
- Consolidated all transport demos into `07_transport_showcase.rs`
- Merged all elicitation patterns into `08_elicitation_complete.rs`
- Fixed all compilation errors across examples
- Every example now works end-to-end without placeholders
- **New two-terminal HTTP examples**: `08_elicitation_server.rs` and `08_elicitation_client.rs` for real-world testing

### 🚀 Developer Experience Improvements
- **📢 Deprecation: Simplified Feature System** - `internal-deps` feature flag is now deprecated (will be removed in 2.0.0)
  - Core framework dependencies are now included automatically - no manual setup required!
  - **Migration**: Remove `internal-deps` from your feature lists for cleaner configuration
  - **Before**: `features = ["internal-deps", "stdio"]` → **After**: `features = ["minimal"]` or `features = ["stdio"]`
  - **Backwards compatible**: Old feature combinations still work but show deprecation warnings
  - **Rationale**: Eliminates user confusion since these dependencies were always required
- **Enhanced Error Handling**: New `McpErrorExt` trait with ergonomic error conversion methods
  - `.tool_error("context")?` instead of verbose `.map_err()` calls
  - `.network_error()`, `.protocol_error()`, `.resource_error()`, `.transport_error()` methods
  - Automatic `From` trait implementations for common error types (`std::io::Error`, `reqwest::Error`, `chrono::ParseError`, etc.)
- **Improved Prelude**: Enhanced documentation showing that `use turbomcp::prelude::*;` eliminates complex import chains
- **Better Feature Discovery**: Comprehensive 🎯 Feature Selection Guide in documentation and Cargo.toml
  - Clear recommendations for `minimal` vs `full` feature sets
  - Beginner-friendly guidance with specific use cases
  - Prominent placement of minimal features for basic tool servers
- **Comprehensive Method Documentation**: New 📚 Generated Methods Reference documenting all `#[server]` macro-generated methods
  - Transport methods (`run_stdio()`, `run_http()`, `run_tcp()`, etc.)
  - Metadata and testing methods (`server_info()`, tool metadata functions)
  - Context injection behavior and flexible parameter positioning

### ✨ New Features

#### 🎯 Complete MCP Protocol Support with New Attribute Macros
**MAJOR: Four new attribute macros completing MCP protocol coverage**

- **`#[completion]`** - Autocompletion handlers for intelligent parameter suggestions
  ```rust
  #[completion("Complete file paths")]
  async fn complete_path(&self, partial: String) -> McpResult<Vec<String>> {
      Ok(vec!["config.json".to_string(), "data.txt".to_string()])
  }
  ```
- **`#[elicitation]`** - Structured input collection from clients with schema validation
  ```rust
  #[elicitation("Collect user preferences")]
  async fn get_preferences(&self, schema: serde_json::Value) -> McpResult<serde_json::Value> {
      Ok(serde_json::json!({"theme": "dark", "language": "en"}))
  }
  ```
- **`#[ping]`** - Bidirectional health checks and connection monitoring
  ```rust
  #[ping("Health check")]
  async fn health_check(&self) -> McpResult<String> {
      Ok("Server is healthy".to_string())
  }
  ```
- **`#[template]`** - Resource template handlers with RFC 6570 URI templates
  ```rust
  #[template("users/{user_id}/profile")]
  async fn get_user_profile(&self, user_id: String) -> McpResult<String> {
      Ok(format!("Profile for user: {}", user_id))
  }
  ```

#### 🚀 Enhanced Client SDK with Completion Support
**NEW: `complete()` method in turbomcp-client**
```rust
let completions = client.complete("complete_path", "/usr/b").await?;
println!("Suggestions: {:?}", completions.values);
```

#### 🌐 Advanced Transport & Integration Features
- **Configurable HTTP Routes**: Enhanced `/mcp` endpoint with `run_http_with_path()` for custom paths
  - Default `/mcp` route maintained for compatibility
  - Flexible routing with `into_router_with_path()` for Axum integration
  - Support for existing router state preservation
- **Advanced Axum Integration**: Production-grade integration layer for existing Axum applications
  - State-preserving merge capabilities for "bring your own server" philosophy
  - Zero-conflict route merging with existing stateful routers
  - Tower service foundation for observability and error handling
- **Streamable HTTP Transport**: MCP 2025-06-18 compliant HTTP/SSE transport with streaming capabilities
- **Client Plugin System**: Extensible plugin architecture for client customization  
- **LLM Integration**: Comprehensive LLM provider system with sampling protocol
- **Bidirectional Handlers**: Full support for MCP handler types:
  - ElicitationHandler for server-initiated prompts
  - LogHandler for structured logging
  - ResourceUpdateHandler for file change notifications
- **Enhanced Builder API**: Improved ServerBuilder and ClientBuilder patterns

### 🛠 Improvements
- **Simplified API surface** while maintaining full functionality
- **Enhanced Cargo.toml**: Reorganized feature flags with clear descriptions and recommendations
- **Better error messages** and compile-time validation
- **Improved test coverage** with real integration tests (800+ tests passing)
- **Updated all dependencies** to latest versions
- **Enhanced documentation** with clear examples and comprehensive method reference
- **Ergonomic imports**: Single prelude import provides everything needed for most use cases
- **Production-ready error handling**: Comprehensive error conversion utilities eliminate boilerplate

### 🐛 Bug Fixes
- Fixed schema generation in macro system
- Resolved handler registration issues
- Fixed transport lifecycle management
- Corrected async trait implementations

### 📚 Documentation
- Complete examples guide with difficulty ratings
- Learning path from "Hello World" to production
- Feature matrix showing which examples demonstrate what
- Clear explanation of builder vs macro trade-offs

### 🏗 Internal Changes
- Cleaned up legacy code and unused files
- Improved module organization
- Better separation of concerns
- Consistent error handling patterns

## [1.0.4] - 2025-01-07

### Added
- Initial production release
- Core MCP protocol implementation
- Macro-based server definition
- Multi-transport support (STDIO, HTTP, WebSocket, TCP)
- Comprehensive tool and resource management
- Elicitation support for server-initiated prompts

## [1.0.3] - 2025-01-06

### Added
- Sampling protocol support
- Roots configuration
- Enhanced security features

## [1.0.2] - 2025-01-05

### Added
- OAuth 2.0 authentication
- Rate limiting
- CORS support

## [1.0.1] - 2025-01-04

### Added
- Basic MCP server functionality
- Tool registration system
- Resource management

## [1.0.0] - 2025-01-03

### Added
- Initial release
- Basic MCP protocol support
- STDIO transport
