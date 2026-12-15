# TurboMCP

[![Crates.io](https://img.shields.io/crates/v/turbomcp.svg)](https://crates.io/crates/turbomcp)
[![Documentation](https://docs.rs/turbomcp/badge.svg)](https://docs.rs/turbomcp)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](./LICENSE)

**The Rust toolkit for MCP servers you'd actually put in production.**

Write your tools as ordinary async functions. TurboMCP generates their
schemas, works out what your server can do, and serves it on every current
revision of the [Model Context Protocol](https://modelcontextprotocol.io)
from the same code, over stdio, HTTP or WebSocket. When the server outgrows
a laptop, the parts you'd otherwise build yourself are already here: OAuth,
OpenTelemetry, middleware, composition, per-caller visibility and a gateway.
The client half ships too.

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

That's a complete MCP server. The `name` argument became a JSON Schema, the
server advertises tools because it has one, and any MCP client can launch it.
Serving it over HTTP instead is one line (feature `http`):
`Hello.into_server().serve(Http::bind(addr)).await`.

## Why TurboMCP

### You write the logic, the macro writes the protocol

`#[server]` turns an `impl` block into a full server. Arguments come from the
function signature, schemas are generated, and the capabilities a server
advertises are derived from the `#[tool]`, `#[resource]` and `#[prompt]`
methods it actually has, so the two can't drift apart. Tool names are checked
against the spec at compile time, along with duplicates. Return `Json<T>` and
you get typed structured output with a generated `outputSchema`. A tool that
fails returns an error the model can read and act on, while internal error
text stays in your server log.

### One server, three protocol revisions

The same handlers answer `2025-06-18`, `2025-11-25` and the stateless
`2026-07-28`. They see version-neutral types, and every wire shape is a
generated, exhaustively checked conversion, so clients upgrade on their own
schedule and your code doesn't change with them. Asking the user a question
mid-call works the same way on old sessions and on the new stateless
round trips.

### Production pieces are built in

- **Auth on both sides.** Bearer validation for your server (JWTs against a
  JWKS, or RFC 7662 introspection), RFC 9728 metadata, and per-tool scopes:
  `#[tool(scopes("admin"))]`. On the client, the OAuth 2.1 auth-code flow
  with PKCE, discovery, registration and refresh.
- **Observability.** OpenTelemetry traces and metrics for every request, W3C
  trace context carried through `_meta`, spans kept free of personal data,
  and OTLP export over gRPC or HTTP.
- **Middleware is just `tower`.** The dispatcher is a `tower::Service`, so
  rate limits, timeouts, audit logs and policy are ordinary layers. Typed
  interceptors see the same parameters and results as your handlers on every
  revision, so a redaction written once can't be bypassed.
- **A hardened HTTP endpoint.** Origin checks, size caps, idle-session
  reaping, rate limiting by identity, and a panicking handler that answers
  with an error instead of taking the connection down.

### Grow from one server to many

`Composite` serves several servers as one. `mount` puts a server under a
prefix (`weather__forecast`). `mount_flat` keeps its names, so you can split
a large server into focused ones without any client noticing.
`with_visibility` decides per caller which tools exist at all, by tag, by
scope or by any closure you write. A hidden tool is refused exactly as if it
didn't exist.

```rust,ignore
let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
    .mount("weather", Weather.into_server())?
    .mount("news", News.into_server())?
    .mount_flat(Health.into_server())?;
```

The gateway goes further: `RemoteServer` mounts any other MCP server, local
command or remote URL, beside your own tools under one auth and visibility
policy. The `turbomcp` CLI runs that gateway from an `mcpServers` config and
can list, call and probe any server from your terminal.

### The newest parts of the protocol

The Tasks extension runs long work in the background, including tools that
ask the user a few questions first and then become a task. MCP Apps, Agent
Skills and Events are implemented on both server and client as optional
extensions.

### A client you can test with

The typed client negotiates the version, drives task results to completion,
and cancels a call on the server when you stop waiting for it. Point it at
your server in memory and your tests exercise the real protocol on every
revision, with no ports or processes involved.

## Tested against the spec and the other SDKs

- **The official MCP conformance suite, both directions.** As a server:
  281 checks, 276 pass, 0 fail, 5 informational, including nine of the ten
  Tasks scenarios (the harness skips the tenth on every server). As a client:
  534 distinct scenario checks, 0 failures, OAuth included. The suite's own
  `tier-check` scores 67 of 67 required server scenarios and 50 of 50 client
  ones.
- **Interop with the official SDKs on every change.** A TurboMCP client
  against an rmcp server and the reverse, plus tool calls in both directions
  over HTTP with the official TypeScript, Python and Go SDKs. With the
  TypeScript SDK, elicitation, progress and cancellation run both ways too.
- **Long-haul and hostile input.** A four-hour mixed HTTP soak gates every
  release. Every decoder that reads untrusted input is fuzzed. `cargo-deny`,
  semver and MSRV checks run on every push, and the `no_std` core builds for
  `wasm32`.

The details, fixture corrections included, are in
[`crates/turbomcp-conformance`](crates/turbomcp-conformance/fixtures/README.md)
and [docs/TESTING.md](docs/TESTING.md).

## TurboMCP or rmcp?

[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) is the official
Rust SDK, and it's a good one. We test against it on every change, in both
directions, so you can mix them freely.

**Reach for TurboMCP** when your server is heading for real users: you want
auth, telemetry and middleware without assembling them yourself, several
servers or a remote one behind one endpoint, different callers seeing
different tools, or the Events extension. It's also the shortest path from a
plain async function to a served tool.

**Reach for rmcp** when your server has to serve the older `2024-11-05` or
`2025-03-26` revisions (TurboMCP's client connects to servers on them, but its
server doesn't speak them), or you'd rather build on the SDK maintained in the
`modelcontextprotocol` organization.

On speed the two are close. In our latest run at 64 concurrent callers,
TurboMCP had higher throughput and rmcp a lower p99.
[docs/PERFORMANCE.md](docs/PERFORMANCE.md) has the numbers, the machine and
the commands to rerun them.

## Get started

v4 is a release candidate, so name the version (a bare `cargo add turbomcp`
picks the stable 3.x line):

```toml
[dependencies]
turbomcp = "4.0.0-rc.2"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tracing-subscriber = "0.3"
```

Then:

- the [`turbomcp` crate README](crates/turbomcp/README.md) tours tools,
  resources, prompts, structured output, HTTP and every feature flag;
- [`examples/`](crates/turbomcp/examples/) has 24 runnable examples, from
  `hello_world` to a gateway, an OAuth-protected HTTP server and in-memory
  testing;
- [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) covers limits, security contracts
  and running it in production.

## Status

`4.0.0-rc.2` is the release candidate for 4.0.0. Until 4.0.0, the API changes
only to fix a defect. It's a ground-up rewrite; the stable line is `3.x`, and
[`MIGRATION.md`](crates/turbomcp/MIGRATION.md) covers moving from v3, where
the common macro surface stays source-compatible. Edition 2024, MSRV 1.95.

Found something broken or awkward? Please
[open an issue](https://github.com/Epistates/turbomcp/issues).

<details>
<summary>Workspace crates</summary>

Most projects depend on `turbomcp` alone; it re-exports what you need.

| Crate | Role |
|---|---|
| `turbomcp` | The SDK facade: re-exports, prelude, examples |
| `turbomcp-macros` | `#[server]`, `#[tool]`, `#[resource]`, `#[prompt]` |
| `turbomcp-core` | `no_std` foundation: `McpError`, `ProtocolVersion`, JSON-RPC, `_meta`, the wire codec (serde_json, opt-in SIMD via sonic-rs) |
| `turbomcp-protocol` | Neutral types, date-versioned wire shapes, version dispatch |
| `turbomcp-service` | The `tower`-shaped protocol seam, transport trait, shared RPC middleware, stdio |
| `turbomcp-server` | Handler registry, dispatcher, `ServerBuilder`, composition, visibility, graceful shutdown |
| `turbomcp-client` | Typed client: handshake, version negotiation, neutral API |
| `turbomcp-transport-http` | Streamable HTTP server (axum) and client, with WebSocket as a route on the same endpoint |
| `turbomcp-auth` | OAuth 2.1 resource-server auth (bearer validation, RFC 9728) |
| `turbomcp-telemetry` | OpenTelemetry tracing and metrics |
| `turbomcp-ext-tasks` | Tasks extension (`io.modelcontextprotocol/tasks`, SEP-2663) |
| `turbomcp-ext-apps` | MCP Apps (`io.modelcontextprotocol/ui`) |
| `turbomcp-ext-skills` | Agent Skills (`io.modelcontextprotocol/skills`) |
| `turbomcp-ext-events` | Events (`io.modelcontextprotocol/events`): polling, push and webhooks |
| `turbomcp-proxy` | The embeddable gateway: remote MCP servers as mountable, version-translating servers |
| `turbomcp-cli` | The `turbomcp` command: the gateway over an `mcpServers` config, plus `tools`, `call`, `probe` and more against any server |

</details>

## License

MIT
