# turbomcp-auth

TurboMCP v4 supports both OAuth 2.1 resource servers and clients.

- The default `resource-server` and `jwt` features enable HTTP bearer authentication, JWT validation with static keys, audience binding and protected resource metadata.
- Add `http-jwks` to fetch signing keys or `introspection` to validate opaque tokens. For opaque tokens alone, disable defaults and select `resource-server` and `introspection`.
- Enable `oauth-client` for discovery, registration, authorization code with PKCE, client credentials and enterprise authorization.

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
