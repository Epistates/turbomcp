# turbomcp-protocol

The TurboMCP v4 protocol layer provides version-neutral handler types
(`neutral`) and conversions to the generated wire types. Both clients and
servers support `2025-06-18`, `2025-11-25` and `2026-07-28`. Clients also
support `2024-11-05` and `2025-03-26` for older servers.

Use `neutral` for the stable handler API. Generated wire modules track
upstream schemas and are outside the compatibility guarantee. Disable
default features for `no_std + alloc`. The crate supports wasm32.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## License

MIT
