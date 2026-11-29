# turbomcp-transport-http

The TurboMCP v4 Streamable HTTP transport, both halves:

- **`server`** (default): the axum 0.8 endpoint. POST + per-request SSE upgrade, the legacy GET stream, sessions (`Mcp-Session-Id`, DELETE termination), Origin/Host guards, and the auth/rate-limit seams.
- **`client`**: `HttpClientTransport` for `turbomcp-client`. Session recovery, SSE resumption, cancellation by disconnect, bearer sources, custom `reqwest` clients and headers. **`oauth`** adds the challenge-driven OAuth 2.1 bearer source.
- **`websocket-server`** and **`websocket-client`**: WebSocket (not an MCP-spec transport), one half at a time. The server half is a route on the HTTP endpoint, behind the same guards; the client half is `WebSocketClientTransport` (`wss://` included). **`websocket`** turns on both, for whichever of `server` and `client` is on.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## Contracts and validation

See [deployment and migration](https://github.com/Epistates/turbomcp/blob/main/docs/DEPLOYMENT.md)
for authoritative catalog lookup, runtime schema validation, identity ownership,
OAuth network policy, trusted proxies, and default resource limits. See
[critical test coverage](https://github.com/Epistates/turbomcp/blob/main/docs/TESTING.md)
for the relevant regression and independent interoperability checks.

## License

MIT
