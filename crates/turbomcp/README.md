# turbomcp

A ground-up Rust SDK for the [Model Context Protocol](https://modelcontextprotocol.io),
both halves of the protocol — server **and** client — with a macro-driven,
zero-boilerplate surface and strict spec compliance as a feature.

> **Status: `4.0.0-rc.1` — the release candidate for `4.0.0`.** Until
> `4.0.0`, only defect fixes change the API. A
> ground-up rewrite of `turbomcp` for the v4 major version; the stable line is
> `3.x`. Edition 2024, MSRV 1.95. Both halves pass the official MCP conformance
> suite with zero failures, skips, or warnings using pinned client fixture
> corrections. They interoperate in both directions, on `2025-11-25` and
> `2026-07-28`, with the official SDKs: tool calls with the Rust (rmcp 3.x,
> in-process), TypeScript, Python and Go SDKs (over Streamable HTTP),
> resources and prompts with the Rust SDK, and elicitation, progress and
> cancellation with the TypeScript SDK, verified in-repo. The Rust suite
> also covers negotiation and tool calls in both directions on `2025-06-18`. All three
> advertised revisions (`2025-06-18`, `2025-11-25`, `2026-07-28`) are dated and
> frozen; `2026-07-28` is generated from the released `schema/2026-07-28/`,
> not the RC.

## What you get

- **One macro defines a server.** `#[server]` over an `impl` block turns
  `#[tool]` / `#[resource]` / `#[prompt]` methods into a fully-wired MCP server.
  The macro generates schema derivation code; schema values are initialized once at runtime and cloned for callers, and
  the advertised capabilities are *derived* from which markers are present — they
  can't drift from the implementation.
- **Three protocol revisions, one handler.** The same server answers
  `2025-06-18`, `2025-11-25`, and `2026-07-28`. Your handlers speak
  version-neutral types; the version-specific wire shapes are conversions, not
  signature changes — including dropping, per session, the fields a revision
  predates. Pin the set with `#[server(protocols("2025-11-25", …))]`.
- **Transports behind one builder.** stdio (default), Streamable HTTP (axum),
  and WebSocket. `MyServer.run_stdio()`, or
  `MyServer.into_server().layer(…).serve(Http::bind(addr))`: the runtime wires
  sessions, `DELETE` and graceful shutdown the same with or without
  middleware. WebSocket is a route on the HTTP endpoint, behind its guards:
  `HttpConfig::new().with_websocket(WebSocketConfig::new("/ws"))`.
- **The client too.** A typed `Client` runs the handshake, negotiates the
  version, and speaks the same neutral API, tested against the official SDKs'
  servers. `call_tool` transparently drives task-shaped
  results (including mid-task `input_required`) to completion. Giving up on a
  call — `with_timeout(…)` elapsing, or your own `select!` dropping the future —
  cancels it on the server rather than only locally, in whichever way the
  transport defines: `notifications/cancelled` on stdio and WebSocket, closing
  the request's stream on HTTP.
- **Progressive disclosure.** `with_visibility(…)` decides per caller which
  components exist — by tag, by the scopes a tool declares, or by any closure
  you write. Hidden means *unreachable*, not merely unlisted, and refused
  exactly as something that doesn't exist.
- **Servers compose.** `Composite` serves several servers as one, and a mounted
  server is an ordinary `#[server]` impl that knows nothing about being mounted.
  `mount_flat` keeps a server's names exactly as they are — so a large server can
  be split into focused ones without breaking any client — while `mount` puts one
  under a prefix (`weather__forecast`) where namespacing is what you want. Mix
  both; resource URIs are untouched either way, and capabilities are still
  derived from what the mounts actually have.
- **Middleware is `tower`.** The dispatcher *is* a `tower::Service<McpRequest>`,
  so cross-cutting concerns are ordinary `Layer`s — one `call` for every method
  under every transport; `ServiceBuilder` and layers that keep the seam's
  types (`ConcurrencyLimit`) compose onto an MCP server unchanged, and
  `TimeoutLayer` bounds requests with a proper JSON-RPC timeout answer
  (`tower`'s own `Timeout` changes the error type). No hook list to keep in
  sync with the protocol. When a rule is about *content* rather than frames, typed
  interceptors (`ServerBuilder::with_interceptor`, `intercept::on_call_tool(…)`) see
  the neutral params and result a handler sees, identical on every revision
  and on every path a call takes (plain, task, multi-round-trip), so a
  redaction written once can't be bypassed per tool.
- **Production seams.** OAuth 2.1 on both halves (resource-server bearer
  validation and the client auth-code + PKCE flow), identity-keyed rate
  limiting, OpenTelemetry tracing + metrics, progress/logging, subscriptions,
  response caching (SEP-2549), and bidirectional elicitation (MRTR) — each
  opt-in behind a feature flag.
- **Optional extensions.** Tasks is in the `4.0` scope. Apps and Skills have
  implemented server/client surfaces behind `ext-apps` and `ext-skills`; they
  remain outside the GA promise until their release gates are complete. Events
  is implemented behind `ext-events` / `ext-events-client` with all three
  delivery modes and the same release-gate boundary.

## How this relates to `rmcp`, the official Rust SDK

[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) is the official SDK,
maintained in the `modelcontextprotocol` organization. It is the reasonable
default, and this project is tested against it — cross-SDK interop tests run in
both directions, a TurboMCP client against an rmcp server and the reverse, on
every change, alongside the same matrix over HTTP against the official
TypeScript (v2), Python and Go SDKs.

TurboMCP's interoperability tests pin `rmcp` 3.13. TurboMCP serves three
revisions (`2025-06-18`, `2025-11-25`, `2026-07-28`) using separate generated
wire types and exhaustive conversions to a neutral handler API. It does not
serve `2024-11-05` or `2025-03-26`.

The distinguishing APIs are macro-derived capabilities, typed per-RPC contexts,
composition, caller-specific visibility, and Tower middleware. Conformance and
interoperability are compatibility evidence; they do not establish performance
superiority over another SDK. [Measured performance](https://github.com/Epistates/turbomcp/blob/main/docs/PERFORMANCE.md), including
where rmcp is faster, is published with its method and machine. See
[deployment and migration](https://github.com/Epistates/turbomcp/blob/main/docs/DEPLOYMENT.md)
for the limits and security contracts.

## Quickstart

v4 is a prerelease, so name the version: a bare `cargo add turbomcp` picks the
latest stable 3.x.

```toml
[dependencies]
turbomcp = "4.0.0-rc.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tracing-subscriber = "0.3"
```

```rust
use turbomcp::prelude::*;

#[derive(Clone)]
struct Hello;

#[server(name = "hello", version = "1.0.0")]
impl Hello {
    /// Say hello to someone.
    #[tool(description = "Say hello to someone")]
    async fn hello(&self, name: String) -> McpResult<String> {
        Ok(format!("Hello, {name}!"))
    }
}

#[tokio::main]
async fn main() -> Result<(), turbomcp::ProtocolError> {
    // Logs go to stderr: stdout carries the protocol.
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    Hello.run_stdio().await
}
```

An internal error (a `?` on an I/O or database error inside a tool) reaches
the client as `internal error (ref: <id>; details in the server log)`, and its
text goes to that log. `Hello.into_server().with_verbose_internal_errors()` sends the
text itself, which helps while developing.

Serve the same server over Streamable HTTP instead (feature `http`):

```rust,ignore
use turbomcp::http::{Http, HttpConfig};

Hello.into_server()
    .serve(Http::bind("127.0.0.1:8080".parse()?).with_config(HttpConfig::new()))
    .await?;
```

## Tools, resources, prompts

```rust,ignore
#[server(name = "docs", version = "1.0.0")]
impl Docs {
    /// A tool: arguments come from the signature; the schema is generated.
    #[tool(description = "Add two numbers")]
    async fn add(&self, a: f64, b: f64) -> String { format!("{}", a + b) }

    /// A resource at a fixed URI (resources/list + resources/read).
    #[resource("config://app")]
    async fn config(&self) -> McpResult<String> { Ok(r#"{"debug":false}"#.into()) }

    /// A prompt template; its arguments are the function arguments.
    #[prompt]
    async fn summarize(&self, text: String) -> McpResult<String> {
        Ok(format!("Summarize:\n\n{text}"))
    }
}
```

### Naming, metadata, and protocol selection

A tool's, prompt's, or resource's wire name defaults to the Rust method name;
set `name = "…"` when the two should not be coupled (renaming a Rust method is
otherwise a breaking change for clients) or when the wire name isn't a valid
Rust identifier. Tool names are checked at compile time against the spec's
rules — 1–128 characters of ASCII letters, digits, `_`, `-`, and `.` — and
against each other, so a name real clients would reject or a silently shadowed
duplicate never reaches a release.

```rust,ignore
#[tool(name = "search.web", description = "Search the web")]
async fn search_web(&self, q: String) -> String { … }
```

All three markers also take `title = "…"` (the human-facing display name), and
`#[resource]` takes `mime_type = "…"` — what a client needs to decide how to
render the bytes:

```rust,ignore
#[resource(
    "config://app",
    name = "app-config",
    title = "Application configuration",
    mime_type = "application/json",
)]
async fn config(&self) -> McpResult<String> { … }
```

All three also take `tags("…", …)`, which categorizes a component for catalog
policy — which tools a deployment or a caller should be offered. Tags ride in
the component's `_meta` (`io.turbomcp/tags`), so they survive every protocol
revision and components a sub-server contributes carry their own; read them
back with `turbomcp::tags`. They describe, they don't enforce:
`#[tool(scopes("admin"))]` is the authorization mechanism.

```rust,ignore
#[tool(tags("admin", "dangerous"), scopes("admin"))]
async fn wipe(&self, ctx: &CallToolContext) -> McpResult<String> { … }
```

A server answers all three supported protocol revisions by default. Pin it to the
revision required by your deployment with
`protocols(…)`; an excluded version is refused with `-32022` plus the list of
versions that *are* served:

```rust,ignore
#[server(name = "prod", version = "1.0.0", protocols("2025-11-25"))]
```

Tools return `String`/`&str`, any numeric or `bool` scalar, `()` (empty
success), `Json<T>` (structured output — see below), or a
`neutral::CallToolResult` — each optionally wrapped in `McpResult<_>`. A
returned `McpError` becomes a tool-level error (`CallToolResult { isError }`) the
model can see — not a transport error.

### Structured output

Return `Json<T>` (where `T: Serialize + schemars::JsonSchema`) to produce a typed
result: the value goes in `structuredContent` with a JSON text mirror for
backward compatibility, and the macro generates the tool's `outputSchema` from
`T`.

```rust,ignore
#[derive(serde::Serialize, turbomcp::schemars::JsonSchema)]
#[schemars(crate = "turbomcp::schemars")] // needed when `schemars` is not a direct dependency
struct Stats { count: u64, mean: f64 }

#[tool(description = "Compute stats")]
async fn stats(&self) -> Json<Stats> { Json(Stats { count: 3, mean: 1.5 }) }
```

## Feature flags

| Feature | Enables |
|---|---|
| *(default)* | `server` and `schema-validation` |
| `server` | the server framework: `ServerBuilder`, the `#[server]` macros, stdio, RFC 6570 resource templates |
| `schema-validation` | JSON Schema checks (jsonschema): a server checks tool arguments against `inputSchema`, a client checks `structuredContent` against `outputSchema` |
| `http-server` | Streamable HTTP server endpoint (axum), without the HTTP client transport (use `http-client`) |
| `http-client` | Streamable HTTP client transport (reqwest), without pulling in axum (implies `client`) |
| `http` | server-only convenience alias for `http-server`; never enables `http-client` |
| `websocket-server` | WebSocket (bidirectional, non-spec) as a route on the HTTP endpoint (`http::WebSocketConfig`; implies `http-server`), without the client transport |
| `websocket-client` | the WebSocket client transport (`client::connect_websocket`), without axum (implies `client`) |
| `websocket` | server-only convenience alias for `websocket-server`; never enables `websocket-client` |
| `client` | the typed `Client` + `ConnectMode` negotiation, `client::connect_child` (stdio), SEP-2549 response caching; no HTTP/WebSocket transport unless its `*-client` feature is on |
| `auth` | OAuth 2.1 resource-server auth (bearer validation, RFC 9728 metadata) |
| `auth-jwks` | JWT validation against keys fetched from a JWKS URL (`auth::HttpJwks`; implies `auth`) |
| `auth-introspection` | opaque access tokens checked by RFC 7662 introspection (`auth::IntrospectionValidator`; implies `auth`) |
| `client-oauth` | the OAuth 2.1 *client* flow (auth-code + PKCE, discovery, registration, refresh) → `turbomcp::client::oauth::OAuthSession` |
| `telemetry` | OpenTelemetry tracing + metrics (`TraceContextLayer`, `MetricsLayer`, W3C `_meta` propagation, PII-safe spans) |
| `otlp-grpc` | OpenTelemetry OTLP export (traces + metrics) over gRPC (implies `telemetry`) |
| `otlp-http` | OpenTelemetry OTLP export (traces + metrics) over HTTP (implies `telemetry`) |
| `otlp` | both OTLP exporters |
| `ext-tasks` | the draft Tasks extension (`io.modelcontextprotocol/tasks`, SEP-2663) |
| `ext-skills` | the Skills extension server (`skills/list`, `skills/get`, optional directory reads) |
| `ext-skills-client` | typed Skills discovery and digest/frontmatter verification on `client` |
| `ext-apps` | the MCP Apps server: capability-gated `_meta.ui`, validated `ui://` resources |
| `ext-apps-client` | Apps capability declaration and typed tool/resource `_meta.ui` readers on `client` |
| `ext-events` | the Events extension server: discovery, polling, push, and webhook delivery |
| `ext-events-client` | typed Events discovery, polling, and push subscriptions on `client` |
| `proxy` | the gateway: `proxy::RemoteServer` serves an upstream server as a local, mountable one (HTTP and WebSocket upstreams with `http` / `websocket` or `websocket-client`) |
| `simd` | SIMD JSON (sonic-rs) as the default codec on native x86_64/aarch64; byte-compatible with the serde_json baseline |

## Examples

In [`examples/`](examples/) — run with `cargo run -p turbomcp --example <name>`:

| Example | Shows |
|---|---|
| `hello_world` | the minimal one-tool server |
| `graceful_shutdown` | signal handling + draining in-flight calls cleanly |
| `calculator` | several tools; infallible vs fallible returns |
| `stateful` | shared `Arc<RwLock<…>>` state across requests |
| `validation` | handler-body validation → tool-level errors |
| `resources_prompts` | the non-tool surface: resources + prompts |
| `structured_output` | `Json<T>` → `structuredContent` + generated `outputSchema` |
| `elicitation` | asking the user for input (MRTR + legacy inline) |
| `middleware` | `tower::Layer`s over the dispatcher: one that audits, one that refuses |
| `composition` | three servers mounted under prefixes and served as one |
| `gateway` | a remote MCP server (any command) beside local tools, under one visibility policy, over HTTP (`--features "proxy http"`) |
| `dual_transport` | one server over stdio **and** HTTP (`--features http`) |
| `tasks` | the draft Tasks extension (`--features ext-tasks`) |
| `skills_directory` | a directory-backed Agent Skills server with discovery and directory reads (`--features ext-skills`) |
| `skills_dynamic` | an in-code Skills catalog with a dynamic manifest (`--features ext-skills`) |
| `apps_server` | MCP Apps metadata from `#[tool(ui = …, visibility(…))]` and a CSP/permission-bearing `ui://` resource (`--features ext-apps`) |
| `client` | the other half: a client that spawns `hello_world` and drives it (`--features client`) |
| `http_client` | a client over Streamable HTTP, reading a typed result with `call_tool_as` (`--features http-client`) |
| `http_auth` | an HTTP server that requires OAuth bearer tokens (JWKS-verified JWTs) and a scope on one tool (`--features "http auth-jwks"`) |
| `testing` | testing a server in memory with the real client, on every revision (`cargo test --example testing --features client`) |
| `axum_embed` | the MCP endpoint mounted beside your own routes in an axum app (`--features http`) |
| `telemetry` | OpenTelemetry spans and metrics for every request, exported over OTLP (`--features otlp`) |
| `sampling_progress` | a tool that asks the client's model for a completion and reports progress, plus argument completion (`--features client`) |
| `runtime_tools` | tools registered while the server runs, and the list-changed notification clients get (`--features client`) |

## Migrating from v3

See [`MIGRATION.md`](MIGRATION.md) for the v3 → v4 deltas.

## License

MIT

See the [conformance fixture record](https://github.com/Epistates/turbomcp/blob/main/crates/turbomcp-conformance/fixtures/README.md)
for the exact corrections and unmodified-upstream reproduction command.
