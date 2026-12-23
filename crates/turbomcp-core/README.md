# turbomcp-core

The TurboMCP v4 foundation provides `McpError`/`McpResult`, `ProtocolVersion`,
the JSON-RPC message model and codecs, `Identity`, `RequestContext`, and
`_meta` propagation and sanitization.

The default `std` feature enables awaitable cancellation. Disable default
features for `no_std + alloc` with polling-based cancellation. The portable
codec uses serde_json, including on wasm32. The optional `simd` feature
enables `std` and selects sonic-rs on x86_64 and aarch64.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## License

MIT
