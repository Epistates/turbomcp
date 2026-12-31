# Migrating from v3 to v4

v4 is a ground-up rewrite shipped as the same `turbomcp` crate at a new major
version (`4.x`). The macro surface — `#[server]`,
`#[tool]`, `#[resource]`, `#[prompt]` over a `Clone` struct — is intentionally
source-compatible for the common case, so simple servers port with little more
than a version bump. The deltas below are the places where v4 deliberately
differs.

## Updating from 4.0.1 to 4.1.0

This is a backward-compatible minor release on `4.x` (MSRV 1.95 unchanged).
Upgrade all TurboMCP crates together. Review these tightened defaults and
deprecations:

- Non-loopback HTTP binds without an authenticator now refuse to start unless
  you opt in with `HttpConfig::with_unauthenticated_remote_allowed(true)`
  (`--proxy-allow-unauthenticated-remote` in `turbomcp-cli`).
- Duplicate `MCP-Protocol-Version`, `Mcp-Session-Id` and `Last-Event-ID` HTTP
  headers are unconditionally rejected with `HEADER_MISMATCH`.
- OAuth 2.1 cross-origin authorization callbacks enforce RFC 9207 `iss` by
  default (`OAuthClient::with_allow_missing_response_issuer(true)` opts out).
- Directory Skills catalogs exclude hidden dotfiles by default (use
  `SkillCatalog::from_dir_with_policy` with
  `DirectoryPolicy::default().with_include_hidden(true)` to opt in).
  `SkillRef::new` is deprecated in favor of `SkillRef::for_server` with a
  host-assigned `server_id`. `turbomcp-ext-apps` blocks direct `tools/call` on
  app-only tools for non-Apps clients.
- Events webhook subscriptions enforce a 30-second minimum TTL (configurable
  via `WebhookLimits` and `EventsExtensionBuilder::with_webhook_limits`).
  `WebhookConfig::allow_no_expiry` is deprecated and ignored by the in-memory
  webhook service.

## Updating from 4.0.0 to 4.0.1

Update the TurboMCP crates together. Supply origins as `scheme://host[:port]`
without a path or trailing slash. Remove credentials and fragments from
`--auth-jwks` and client metadata URLs. The CLI now rejects zero timeouts and
`envFile` inputs over 4 MiB.

## Crate & imports

The crate name and prelude import are unchanged from v3:

```rust
use turbomcp::prelude::*;
```

The prelude still brings in the macros, `McpResult`, `McpError`, the per-RPC
context types, `run_stdio`, and the types a tool takes and returns (`Json`,
`Image`, `Audio`, `Params`). The HTTP transport's `Http` and `HttpConfig` come
from `turbomcp::http`.

## Tool return types

A `#[tool]` may return `String`/`&str`, any numeric or `bool` scalar (→ text),
`()` (empty success), `Json<T>` (structured output), `Image` / `Audio`
(base64 `data` + `mime_type` → an image/audio content block), or a
`neutral::CallToolResult` — each optionally wrapped in `McpResult<_>`. Bare
scalars work as in v3:

```rust
// v3 and v4
#[tool(description = "Add")] async fn add(&self, a: i64, b: i64) -> i64 { a + b }
```

A returned `McpError` becomes a tool-level error (`CallToolResult { isError:
true }`), not a transport error.

### Structured output: `Json<T>`

v3's `Json<T>` carries over. Returning `Json<T>` (with `T: Serialize +
schemars::JsonSchema`) places the value in `structuredContent`, adds a JSON text
mirror, and — new in v4 — makes the macro generate the tool's `outputSchema` from
`T`. `schemars` is re-exported as `turbomcp::schemars`.

```rust
#[derive(serde::Serialize, turbomcp::schemars::JsonSchema)]
struct Stats { count: u64 }

#[tool(description = "Stats")] async fn stats(&self) -> Json<Stats> { Json(Stats { count: 3 }) }
```

(On the `2025-11-25` wire `structuredContent` must be an object, so a `Json<T>`
serializing to a scalar/array is carried in the text mirror only there; the
`2026-07-28` wire accepts any JSON value.)

## Error constructors

Use `McpError::invalid_params` for bad tool arguments — the semantically
correct JSON-RPC error (`-32602`) for input validation (`McpError::invalid_request`
is reserved for malformed JSON-RPC request envelopes, `-32600`):

```rust
// v3
return Err(McpError::invalid_request("age must be positive"));
// v4
return Err(McpError::invalid_params("age must be positive"));
```

Available constructors: `internal`, `invalid_request`, `invalid_params`,
`method_not_found`, `tool_not_found`, `tool_execution_failed`,
`resource_not_found`, `authentication`, `permission_denied`,
`insufficient_scope`, `timeout`, `transport`, `unavailable`.

v3's `unavailable` was retryable. In v4 it means the server can't do this as
it's set up now (a feature not compiled in or configured), so it isn't: use
`transport` or `timeout` for a failure worth retrying.

## Contexts

v4 has a distinct context type per RPC (`CallToolContext`, `GetPromptContext`,
`ReadResourceContext`, `ListToolsContext`, …) instead of one shared
`RequestContext`. Add the relevant context as the first parameter when you need
it; omit it when you don't.

Bidirectional features (elicitation/sampling) live on `ctx.client` for the three
contexts that can carry them (`CallToolContext`, `GetPromptContext`,
`ReadResourceContext`):

```rust
#[tool(description = "Delete after confirmation")]
async fn delete(&self, ctx: &CallToolContext, path: String) -> McpResult<String> {
    let outcome = ctx.client.elicit("confirm", /* ElicitParams */).await?;
    // …
}
```

## Capabilities are derived, not declared

v3 had type-state capability builders. In v4, advertised capabilities are
*derived from the markers you write*: declaring a `#[resource]` is what
advertises the `resources` capability. There is no separate capabilities builder
to keep in sync — it cannot drift from the implementation.

## Three protocol revisions, neutral handlers

One server answers `2025-06-18`, `2025-11-25`, and the `2026-07-28` draft —
the same set v3 served, minus v3's placeholder draft string `DRAFT-2026-v1`
(which no real client sends) and plus the spec's actual one. Handlers speak
version-neutral types (`turbomcp::neutral`); the version-specific wire shapes
are conversions applied at the edges, not changes to your signatures. Most
servers never touch the wire types directly.

That includes shedding what a revision predates. Write a `#[tool(task)]` with
an icon and a title: a `2025-11-25` client sees all three, a `2025-06-18`
client sees the title and neither of the others, and `tasks/*` answers `-32601`
on that session. You write it once.

Narrow the set with `#[server(protocols("2025-11-25", "2026-07-28"))]` when your
deployment intentionally serves a subset of revisions.

## Middleware: `McpMiddleware` → `tower::Layer`

v3's `McpMiddleware` was a trait with one hook per operation (`on_call_tool`,
`on_read_resource`, `on_list_tools`, …), each returning a boxed future, assembled
into a `MiddlewareStack`. v4 has no MCP-specific middleware trait: the dispatcher
*is* a `tower::Service<McpRequest>`, so middleware is a plain
[`tower::Layer`] over it — one `call`, every method, every transport.

The practical differences:

- **The hook list can't fall behind the protocol.** v3 needed a new trait method
  for every new MCP operation, and a middleware written before `completion/complete`
  or `tasks/*` simply never saw them. A v4 layer sees every frame, including
  methods added after it was written.
- **It composes with the tower ecosystem.** `ServiceBuilder`, `timeout`,
  `ConcurrencyLimit`, `load_shed`, `retry`, and anything else written against
  `tower::Service` stack onto an MCP server unchanged.
- **No boxing is required.** v3's hooks returned `Pin<Box<dyn Future>>` per call
  by signature. A v4 layer names its future type, so a pass-through layer like
  `TracingLayer` allocates nothing.

`tower` is re-exported as `turbomcp::tower`, version-matched to the one behind
`McpService` — use it rather than a separate dependency, or the `Layer` you write
won't be the `Layer` the SDK expects.

### Porting a hook

Where v3 gave you a parsed `name: &str` / `args: Value`, v4 gives you the frame;
match on `req.method()` and read `params`. Use the `turbomcp::methods` constants
rather than string literals.

| v3 hook | v4: match `req.method()` on |
|---|---|
| `on_initialize` | `methods::request::INITIALIZE` |
| `on_list_tools` | `methods::request::TOOLS_LIST` |
| `on_call_tool` | `methods::request::TOOLS_CALL` (tool name: `params["name"]`) |
| `on_list_resources` | `methods::request::RESOURCES_LIST` |
| `on_list_resource_templates` | `methods::request::RESOURCES_TEMPLATES_LIST` |
| `on_read_resource` | `methods::request::RESOURCES_READ` (uri: `params["uri"]`) |
| `on_list_prompts` | `methods::request::PROMPTS_LIST` |
| `on_get_prompt` | `methods::request::PROMPTS_GET` |
| `on_shutdown` | not a hook — fire `ServeConfig::shutdown` (a `CancellationToken`) and the driver drains in-flight handlers |

`Next` becomes `self.inner.call(req)`; not calling it is how you short-circuit.
Two things have no v3 analogue and are worth knowing:

- A handler's `McpError` arrives as `Ok(Some(Response { error }))`, not `Err`.
  `Err(ProtocolError)` means the connection machinery failed.
- The driver clones the service stack per request, so layer state must sit behind
  an `Arc`.

Build refusals with `McpError::to_jsonrpc_error(&version)`, the version
from `McpRequest::protocol_version`, so the code matches what the dispatcher
would have produced on that revision. See
[`examples/middleware.rs`](examples/middleware.rs) for an observing layer and a
short-circuiting one, end to end.

Note that **auth and rate limiting are not RPC middleware in v4** — they are
transport-level seams (`HttpConfig::with_authenticator` / `with_rate_limiter`),
because both need the HTTP request (headers, peer address) that a JSON-RPC frame
no longer carries. Per-tool authorization is `#[tool(scopes(…))]`, checked
against `ctx.base.identity`.

## Tags: `ComponentMeta` → `tags(…)` on the markers

v3 attached tags with `#[tool(tags = ["admin"])]` and read them back through
`ComponentMeta`. v4 spells it `tags("admin", "dangerous")` — the same shape as
`scopes(…)` — and accepts it on all three markers:

```rust
// v3
#[tool(description = "Wipe", tags = ["admin", "dangerous"])]
// v4
#[tool(description = "Wipe", tags("admin", "dangerous"))]
```

Read them back with `turbomcp::tags`:

```rust
use turbomcp::tags;

if tags::has(&tool.meta, "admin") { /* … */ }
tags::has_any(&tool.meta, &["experimental", "deprecated"]);
```

Two deliberate differences:

- **The `_meta` key is namespaced.** v3 wrote bare `tags` / `version` keys.
  That is spec-legal — a `_meta` prefix is optional — but unprefixed names are
  exactly where the MCP schema reserves purpose-specific metadata, so a bare
  `tags` squats on a name the spec may define. v4 writes
  `io.turbomcp/tags`. A client or proxy reading v3's key needs updating.
- **There is no per-component `version`.** v3's `ComponentMeta.version` was a
  string whose only operation was exact equality, with no consumer but the
  filter. v4 answers component evolution where clients actually look: the wire
  name (`#[tool(name = "search.v2")]`), which is decoupled from the Rust method
  name for exactly this. `_meta` stays open, so
  `.with_meta_entry("com.example/version", …)` on a hand-built component still
  works if you want one.

Tags **describe, they do not enforce** — the same was true in v3, but it is
worth restating: a tag hides nothing and permits nothing by itself.
`#[tool(scopes("admin"))]` is the authorization mechanism, checked against
`ctx.base.identity`.

## Composition: `CompositeHandler` → `Composite`

v3's `CompositeHandler::new(name, version).mount(handler, "weather")` becomes:

```rust
use turbomcp::{Composite, Implementation};

let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
    .mount("weather", Weather.into_server())?
    .mount("news", News.into_server())?
    .into_server()
    .build();
```

`mount` takes the prefix first and a `ServerBuilder` (what `into_server()`
produces) rather than a bare handler, because that is where a server's
capabilities are registered — the composite advertises exactly what its mounts
between them provide, so capabilities stay derived rather than declared.

Namespacing differs in one place, deliberately:

| | v3 | v4 |
|---|---|---|
| Tools | `{prefix}_{name}` | `{prefix}__{name}` |
| Prompts | `{prefix}_{name}` | `{prefix}__{name}` |
| Resources | `{prefix}://{uri}` | **unchanged** |

- **`__` rather than `_`.** `_` is common *inside* tool names, so
  `weather_get_forecast` is ambiguous about where the prefix ends; the split is
  at the first `__`, and a mount prefix may not contain `__` or end with `_`
  (checked at `mount`). Not `.`, which the spec allows: the Anthropic and
  OpenAI tool APIs accept only `[a-zA-Z0-9_-]{1,64}`. `Composite::separator`
  picks another.
- **Resource URIs are no longer rewritten.** v3's rule produced
  `weather://config://app` for a resource at `config://app` — and more
  fundamentally, a URI is a global identifier a client may hand elsewhere, so
  rewriting it makes it a lie. Two mounts claiming one URI is a genuine
  ambiguity and `resources/list` reports it, the same way the `#[server]` macro
  rejects a duplicate URI within one server. Give each mounted server its own
  scheme or authority.

### Flat mounts, for a catalogue that must not be renamed

`mount_flat` mounts a server whose tools and prompts keep **their own names**:

```rust
let vault = Composite::new(Implementation::new("vault", "1.0.0"))
    .mount_flat(Notes.into_server())?     // read_note stays read_note
    .mount_flat(Graph.into_server())?     // backlinks stays backlinks
    .mount("tasks", TasksPlugin.into_server())?   // tasks__schedule
    .into_server()
    .build();
```

This is what lets an existing server be split into focused ones without breaking
anything that calls it — a client's `read_note` keeps working. Prefixed mounts
remain the right choice for optional or third-party servers. The two mix freely.

v3 had no equivalent: `mount(handler, "")` produced `_read_note`, which is
neither flat nor namespaced. v4 rejects an empty prefix and points at
`mount_flat`.

The trade-off is collisions. Prefixing makes them impossible; flat mounting makes
them **detected**. Two flat mounts exposing one name fails the list that would
have shown both, naming both servers — the protocol gives a client no way to tell
two identical names apart, so dropping one silently would be worse.

That check runs when a list is built, not at mount time, and that is deliberate:
what a server exposes depends on the caller once `with_visibility` is in play, so
a mount-time snapshot — taken with no identity — could report a clash no caller
can reach, or miss one that two privileged callers hit.
`CompositeServer::preflight(request)` runs the same check at startup for an
identity you name, so a bad composition fails on deploy rather than on a client's
first `tools/list`.

One cost worth knowing: an unprefixed `tools/call` has to ask the flat mounts
what they currently serve in order to find the owner, using bounded pagination, so it can cost multiple list requests per call. Dispatching speculatively instead would be unsound — a tool-level failure
is indistinguishable from "I don't have that tool", so a call that genuinely ran
and failed would be retried against the next server, running its side effects
twice.

Two things `mount` rejects rather than silently ignoring:

- **Dispatcher-level settings on a mounted builder** (`with_tasks`,
  `with_session_backend`, `cache_policy`, …). There is one dispatcher and it is
  the composite's; configure it there.
- **A mount that accepts fewer protocol revisions than the composite.**
  Handlers are version-neutral, so a sub-server's `protocols(…)` pin cannot be
  honored once it is mounted — the composite's dispatcher owns wire rendering.
  Narrow the composite with `Composite::protocols(…)` instead.

## Visibility: `VisibilityLayer` → `with_visibility`

v3's `VisibilityLayer::new(handler).with_disabled(ComponentFilter::with_tags(["admin"]))`
becomes a builder setting:

```rust
use std::sync::Arc;
use turbomcp::Visibility;

let dispatcher = MyServer
    .into_server()
    .with_visibility(Arc::new(
        Visibility::new()
            .with_hidden_tags(["internal"])
            .with_declared_scopes_required(),
    ))
    .build();
```

Three differences worth knowing:

- **Hidden means unreachable.** v3 filtered lists. v4 also refuses the call —
  and refuses it *exactly as a component that does not exist* (unknown tool,
  unknown prompt, resource-not-found), because a distinct "forbidden" answer
  would disclose the existence the policy is hiding. Authoritative lookup is enforced on calls; macro-generated tool lookup is
  direct, while custom providers default to bounded catalog pagination. A hidden *template's*
  URIs are refused too, since a template's URIs are not enumerable and checking
  only the concrete list would leave the whole template readable.
- **`with_declared_scopes_required()` closes a real gap.** `#[tool(scopes("admin"))]`
  has always refused the call, but the tool still appeared in `tools/list` for a
  caller who could never use it. Turning this on makes the catalog agree with
  the enforcement. The scopes a tool declares are published in its `_meta`
  (`io.turbomcp/scopes`) so the filter can read them at list time — and so they
  survive being mounted into a `Composite`.
- **There is no session map.** v3's `VisibilityLayer` owned a per-session
  enable/disable map, and its own documentation warned the map leaks without
  explicit cleanup. A v4 policy is a function of `(component, request)` — and
  `VisibleComponent::request` is the whole `RequestContext`, identity included —
  so a deployment that wants per-session unlocking implements `VisibilityPolicy`
  over its own store and owns that store's lifecycle. A bare closure is a
  policy:

  ```rust
  let policy = Arc::new(|c: &VisibleComponent<'_>| {
      c.id != "rotate_keys" || unlocked_for(c.request.identity.subject())
  });
  ```

`ComponentFilter`'s include/exclude/version triple has no direct counterpart:
`with_hidden_tags` covers exclusion, inclusion is the complement of it, and there
is no per-component version to filter on (see the tags section above).

## Tasks

v3 surfaced Tasks one way. In v4 they split by protocol version:

- `2025-11-25`: Tasks are **core** — enable with `ServerBuilder::with_tasks()`.
  Mark individual tools taskable with `#[tool(task)]` (advertised per-tool as
  `taskSupport: optional`; unmarked tools become `forbidden`). If no tool is
  marked, every tool defaults to `optional`.
- `2026-07-28`: Tasks are an **extension** (`io.modelcontextprotocol/tasks`,
  SEP-2663) — enable the `ext-tasks` feature and register
  `TasksExtension` with `ServerBuilder::with_extension(...)`. The modern revision is
  session-less and server-directed (`resultType: "task"`, `tasks/get|update|cancel`,
  `notifications/tasks`).

## Gateway and CLI: `turbomcp-proxy` and `turbomcp-cli`

v3's proxy relayed frames from one backend to one frontend, from a catalogue
it read at startup. v4's is a library: a `RemoteServer` is an upstream served
as if it were local, so it mounts in a `Composite` beside your own tools and
other remotes, under the composite's visibility, interceptors, telemetry and
HTTP authentication. What v3 left out is relayed: sampling, elicitation and
roots requests (to the caller whose call caused them, on any revision),
progress, cancellation, and `list_changed` / `resources/updated` (so a
catalogue change no longer needs a restart). The CLI is one binary,
`turbomcp`, for both the gateway and protocol operations.

| v3 | v4 |
|---|---|
| `turbomcp-proxy inspect --backend stdio --cmd "…"` | `turbomcp probe …` (revisions, capabilities, counts), `turbomcp tools …` |
| `turbomcp-proxy serve --backend stdio --cmd "…" --frontend http --bind ADDR` | `turbomcp proxy --config servers.json --http ADDR` (any number of servers, each under its name), or `RemoteServer` + `Http` in your own binary |
| `--jwt-jwks-uri`, `--jwt-issuer`, `--jwt-audience` | `--auth-jwks`, `--auth-issuer`, `--auth-audience` (plus `--auth-scopes`); RFC 9728 metadata is served |
| `--jwt-secret` (HS256) | Not offered: MCP authorization expects an authorization server's asymmetric keys. Embed with a `JwtValidator` over `StaticJwks` if you must. |
| `--backend tcp` / `--backend unix` | Dropped with those transports. |
| `generate` (Rust codegen), `schema openapi\|graphql\|protobuf` | Not carried over. An OpenAPI adapter is planned post-GA, on the same seam as `RemoteServer`. |
| `RuntimeProxy`, `ProxyService`, `BackendConnector` | `RemoteServer` (`builder`, `connect`, `dial`, `over`), mounted with `Composite::mount` |
| `turbomcp-cli tools list --command "./server"` | `turbomcp tools ./server` |
| `turbomcp-cli tools call NAME --arguments '{…}'` | `turbomcp call NAME --args-json '{…}' …` or `-a key=value` |
| `turbomcp-cli resources list --url …`, `prompts list` | `turbomcp resources …`, `turbomcp prompts …` (plus `read`, `prompt`) |
| `--auth TOKEN` / `MCP_AUTH` | `--bearer TOKEN` / `TURBOMCP_BEARER`, and `--header 'Name: value'` |
| `new`, `build`, `deploy`, `install`, `dev` | Not carried over: use `cargo` and your host's own configuration. |

New in v4, with no v3 counterpart: per-caller or per-session upstream
connections (`UpstreamKey`), OAuth client credentials and RFC 8693 token
exchange to upstreams (`OutboundAuth`), a safe-list environment for stdio
upstreams, network policy for HTTP and WebSocket upstreams, and the
`mcpServers` configuration format MCP hosts share. See
[`turbomcp-proxy`](../turbomcp-proxy/README.md),
[`turbomcp-cli`](../turbomcp-cli/README.md) and the
[`gateway` example](examples/gateway.rs).

## Dropped from v3

Deliberately not carried over to v4:

- **Transports**: TCP and Unix-socket — **dropped in v4**, not deferred. MCP
  defines stdio + Streamable HTTP; no MCP client speaks a raw socket, and those
  transports had no auth or Origin concept. v4 surfaces stdio, HTTP, and
  WebSocket (enable the `websocket` feature; it is a route on the HTTP
  endpoint, `HttpConfig::with_websocket`). Use stdio for local IPC,
  HTTP/WebSocket for network access.

## Companion crates published for v3

These shipped alongside `turbomcp` 3.x. Two are rebuilt for v4; the rest have
**no 4.x release**, so a project using one of them should stay on the `3.x`
line for that piece — the two majors are independent crates and can coexist in
one workspace while you migrate the server/client code.

| v3 crate (3.1.5) | Status in v4 |
|---|---|
| `turbomcp-cli` | Rebuilt for v4 (same crate, binary `turbomcp`): see [the gateway and the CLI](#gateway-and-cli-turbomcp-proxy-and-turbomcp-cli). |
| `turbomcp-proxy` | Rebuilt for v4 (same crate, now a library; the facade's `proxy` feature): see [the gateway and the CLI](#gateway-and-cli-turbomcp-proxy-and-turbomcp-cli). |
| `turbomcp-openapi` | Not ported. Planned post-GA. |
| `turbomcp-wasm` / `turbomcp-wasm-macros` | No WASM *transport* at GA, but the foundation (`turbomcp-core`, with its codec, and `turbomcp-protocol`) builds `no_std` for `wasm32-unknown-unknown` — CI enforces it on every run. The bindings layer is a later effort. |
| `turbomcp-grpc` | Not ported, and unlikely to be: gRPC is not an MCP-spec transport. |
| `turbomcp-dpop` | Not ported. DPoP (RFC 9449) is still absent from the MCP spec. |

`turbomcp-tcp`, `turbomcp-unix`, `turbomcp-transport-streamable`, `turbomcp-wire`,
and `turbomcp-types` were internal decompositions of the v3 SDK; their roles are
covered by the v4 crates in the table at the top of the [README](README.md).

## alpha.3 to alpha.4

See the [alpha migration and deployment guide](../../docs/DEPLOYMENT.md) for
authoritative lookup, runtime schema enforcement, session/task ownership,
subscription context, OAuth orchestration, and HTTP resource limits.

## alpha.5 to alpha.6

The CHANGELOG's "Upgrading from 4.0.0-alpha.5" list covers the renames and
moves, which the compiler points at. Two changes compile unchanged and behave
differently:

- **Cancellation is cooperative.** A cancelled call (`notifications/cancelled`,
  the call limit, an HTTP client disconnecting) fires the handler's
  `ctx.base.cancellation` and lets it run on, its result discarded. alpha.5
  dropped it at its next `.await`. A handler with side effects, one that
  places an order after waiting for approval say, has to check the token
  before it acts, or the server can keep the old behavior with
  `.with_cancellation(Cancellation::Abort)` on its builder.
- **stdio closes with a 2-second grace.** When standard input closes,
  calls in flight get `ServeConfig::eof_grace` (2 s) to answer, then their
  cancellation fires. alpha.5 gave them the whole drain window (30 s). A
  script that closes its input and waits on a long call needs a longer
  grace: serve `Pipe::new(transport).with_config(ServeConfig::new()
  .with_eof_grace(…))`.

## alpha.6 to beta.1

beta.1 freezes the API, so this is the last prerelease with breaking changes
in bulk. The `4.0.0-beta.1` section of the CHANGELOG lists each one; most are
renames the compiler points at.

- **Setters are `with_*`.** `HttpConfig::new().max_body_bytes(n)` is
  `.with_max_body_bytes(n)`, and the same holds on every builder. Two names
  changed beyond the prefix: `HttpConfig`'s `max_concurrent_requests` and
  `shutdown_timeout` are `with_max_in_flight` and `with_drain_timeout`.
- **Mounting HTTP.** `turbomcp::http::router(server, config)` is
  `service(server, config)`, a `tower` service; in axum, mount it with
  `Router::fallback_service`. `serve_http(addr, server, config)` is
  `server.serve(Http::bind(addr).with_config(config))`.
- **Building enum variants and spec types.** Variants and structs that may
  grow are `#[non_exhaustive]`: build them with their constructors
  (`Identity::bearer(sub, claims)`, `AuthDecision::challenge(401, header)`,
  `AuthPrincipal::new(sub, claims)`, `Icon::new(src).with_theme(…)`), and
  match them with `..`.
- **Client handlers** have one method each, taking a `&HandlerContext`:
  `async fn elicit(&self, ctx: &HandlerContext, request: ElicitParams) ->
  ClientResult<ElicitOutcome>`. Wrap a former `elicit` body in `Ok(…)`.
- **Auth keys.** `turbomcp::auth::{Algorithm, VerifyingKey, SigningKey}`
  replace `jsonwebtoken`'s types, and `JwkSource::decoding_key` is
  `verifying_key`.
- **Sessions.** `SessionBackend` and `TaskBackend::end_session` take a
  `&SessionId`, and `set_log_level` is `update(id, &|state| …)`.
- **Hooks.** `#[on_cancelled]` takes `ctx: &CancelledContext` first.
- **Client modes.** `ConnectMode::Modern` / `Legacy` are `Stateless` /
  `Stateful`.
- **`Implementation`.** `description`, `website_url` and `icons` are fields
  now, no longer entries in `extra`.
- **The `turbomcp` command.** Move an entry's gateway settings into a
  `"turbomcp": { … }` object, use `--mode stateless|stateful`, and
  `call --args-json` for a JSON object of arguments.

## beta.2 to beta.3

The CHANGELOG's "Upgrading from 4.0.0-beta.2" list covers what fails to
compile, and the compiler points at each: `client-oauth` builds that also
serve HTTP add the `http` feature; an argument given twice to `#[server]`, a
marker or `icon(…)`, or one on `#[completion]` or a hook, comes out; and
`#[mcp_header]` stays only on a tool's own primitive parameters, and an
empty `scopes("")` entry is refused. These compile unchanged and behave
differently:

- **A cancelled handler that ignores its token is stopped.** Under the
  default, cooperative cancellation, a handler has 30 s after its token
  fires to stop on its own, then is dropped at its next `.await`, as under
  `Cancellation::Abort`. A handler that has to finish its work whatever
  happens to the request should move that work onto a task of its own, or
  the server can set `.with_cancellation_grace(None)` on its builder to keep
  beta.2's run-to-completion.
- **A frame that repeats an envelope key is refused.** A client that sends
  `id` or `method` twice gets `-32600`; beta.2 used the last copy.
- **New default limits refuse traffic beta.2 took.** One client holds at
  most 64 WebSocket connections (`429` past it): behind a reverse proxy,
  set `HttpConfig::with_trusted_proxies`, or every anonymous client counts
  as the proxy's address and shares those 64
  (`WebSocketConfig::with_max_connections_per_client` raises it). A
  connection holds at most 64 `subscriptions/listen` subscriptions. And
  `GovernorRateLimiter` gives at most 65,536 callers a bucket of their own
  (`with_max_keys`); past that, a new caller takes the place of one whose
  bucket has refilled, or shares an overflow bucket with the others.
- **Redacted span values change.** Subjects, addresses and session ids hash
  to new values under the same `RedactionKey`. A dashboard or join that
  matches hashes across the upgrade needs to start from the new ones.
- **The deprecated OAuth discovery helpers still work.** Moving to
  `discover_protected_resource_with` and the other `_with` functions is a
  matter of passing a `PolicyHttpClient` where the `reqwest::Client` went:
  for URLs a server named, build one with `PolicyHttpClient::public_only()?`
  (it returns a `Result`) and pass `&http`.
