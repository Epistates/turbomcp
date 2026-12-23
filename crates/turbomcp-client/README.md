# turbomcp-client

The TurboMCP v4 typed client: `ClientBuilder` + `ConnectMode` version negotiation, the neutral typed API, the MRTR input-required loop, task auto-driving, `#[mcp_header]` mirroring, and the SEP-2549 response cache with `list_changed` invalidation. It runs over any `Transport`: stdio child processes here, Streamable HTTP via [`turbomcp-transport-http`](https://crates.io/crates/turbomcp-transport-http)'s `http-client` feature.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## Legacy batches

The stdio child and Streamable HTTP transports accept JSON-RPC batches only
after negotiating `2025-03-26`. Each line, JSON body or SSE event has a
64 MiB default limit. A batch must contain 1 to 1,024 members. Clients
validate the complete array before processing its members in order.

A malformed response with a readable id fails its waiting call. A malformed
server request with a readable id gets an error reply. Other valid members
continue. An invalid array on stdio has no reliable correlation id, so the
client skips that line and pending calls keep their deadlines. An invalid
array on a POST fails that POST's call. The standalone GET stream accepts
only server requests and notifications.

When wrapping `LineTransport::with_batches()`, forward `Transport::send_with`
including the `WireVersion` fact on `notifications/initialized`. The
transport resets batch permission on a new `initialize`.

## Contracts and validation

See [deployment and migration](https://github.com/Epistates/turbomcp/blob/main/docs/DEPLOYMENT.md)
for authoritative catalog lookup, runtime schema validation, identity ownership,
OAuth network policy, trusted proxies, and default resource limits. See
[critical test coverage](https://github.com/Epistates/turbomcp/blob/main/docs/TESTING.md)
for the relevant regression and independent interoperability checks.

## License

MIT
