# turbomcp-proxy

The embeddable MCP gateway for [TurboMCP](https://github.com/Epistates/turbomcp) v4.

A `RemoteServer` connects to an upstream MCP server (a command over stdio, or
a Streamable HTTP / WebSocket endpoint) and serves it as if it were local: it
implements the same capability traits a `#[server]` does by forwarding to the
upstream. So everything that applies to a local server applies to a remote
one:

- **Bridge** a server across transports and revisions: a stdio-only server on
  HTTP, a `2025-11-25` server to `2026-07-28` clients and back.
- **Aggregate** many behind one endpoint: mount remotes beside your own tools
  in a `Composite`, under a prefix (`github__create_issue`) or flat.
- **Govern** them with the stack you already run: authentication, rate
  limits, per-caller visibility (a hidden upstream tool is indistinguishable
  from a nonexistent one), interceptors, OpenTelemetry.

```rust
use turbomcp::prelude::*;
use turbomcp::proxy::{OutboundAuth, RemoteServer, Upstream};
use turbomcp::http::{Http, HttpConfig};

let github = RemoteServer::builder(Upstream::http("https://api.githubcopilot.com/mcp/"))
    .with_auth(OutboundAuth::bearer(std::env::var("GITHUB_TOKEN")?))
    .connect()
    .await?;
let files = RemoteServer::connect(Upstream::stdio(
    "npx", ["-y", "@modelcontextprotocol/server-filesystem", "/srv/docs"],
))
.await?;

let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
    .mount("github", github.clone().into_server())?
    .mount("files", files.clone().into_server())?
    .into_server()
    .layer(tower::layer::util::Identity::new());
github.forward_changes_to(gateway.notifier());
files.forward_changes_to(gateway.notifier());
gateway.serve(Http::bind(addr).with_config(HttpConfig::new())).await?;
```

What a remote advertises is what its upstream advertised in the handshake.
The caller's token is never passed upstream: the proxy authenticates as
itself, with a static token or OAuth client credentials at the upstream's
own authorization server (`OutboundAuth`, feature `oauth`), stepping up
there when the upstream asks for more scope. Or it acts for each caller
by token exchange (RFC 8693): the caller's token, retained by the
gateway's authenticator, is exchanged for one issued for the upstream, so
the upstream sees who is calling without ever seeing the caller's token.
Both OAuth grants are for HTTP upstreams; a WebSocket upstream takes a
static token. A stdio upstream inherits only
what a program needs of the proxy's environment, and HTTP and WebSocket
upstreams can be held to a `NetworkPolicy` (SSRF and DNS rebinding checked
at every connect). Cancellation, progress and trace context cross the hop, and a stdio
upstream gets the specification's shutdown sequence (stdin closed, then
`SIGTERM`, then `SIGKILL`, to its whole process group).

An upstream that asks for input asks the downstream caller whose call
caused it, whatever revision each side speaks: a `2025-*` caller is asked
inline, a `2026-07-28` caller gets an `InputRequiredResult` and retries. A
request the proxy can't attribute to a caller is refused, never shown to
someone it may not belong to. Elicitation is forwarded by default, named
after the upstream that asks; sampling (the caller's model, on the
upstream's prompt) and roots (the caller's files) only with
`with_forward_sampling(true)` and `with_forward_roots(true)`. An upstream announces changes only
to resources it lists or templates, so in a composite one upstream can't
send another's subscribers to re-read.

Which upstream connection serves a call is its `UpstreamKey`: one shared
connection, one per authenticated caller, or one per downstream session.
The default follows the revision the upstream speaks. A `2026-07-28`
upstream says whose each request for input is, so one connection serves
everyone; a `2025-*` upstream may ask where nothing says whose call caused
it (on its standalone HTTP stream, or anywhere on stdio and WebSocket), so
each caller gets its own (and, for stdio, its own child process, which
also keeps per-user upstream state apart). A
connection kept for one authenticated caller or one session closes once
idle, unless it holds a resource subscription; the one every caller shares
never does, so a stateful upstream behind it (a browser, a terminal) keeps
its state. A dead connection is replaced on the next call. Connections
are capped in all (`with_max_connections`) and per caller
(`with_max_connections_per_caller`); past a cap a call is refused, never another
caller's connection closed.

```rust,ignore
let remote = RemoteServer::builder(Upstream::stdio("my-server", ["--stdio"]))
    .with_key(UpstreamKey::Session)
    .with_idle_timeout(Duration::from_secs(300))
    .connect()
    .await?;
// Close each session's upstream when the session ends.
let server = remote.clone().into_server().with_session_observer(Arc::new(remote));
```

Use it through the facade: `turbomcp = { version = "4.0.0", features = ["proxy", "http"] }`.
