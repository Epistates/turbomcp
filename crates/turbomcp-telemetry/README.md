# turbomcp-telemetry

TurboMCP v4 observability on the OpenTelemetry MCP semantic conventions: traces (`TraceContextLayer`: server spans named `{mcp.method.name} {target}`, W3C context via MCP `_meta`, identity and session id as keyed HMAC hashes) and metrics (`MetricsLayer`: `mcp.server.operation.duration` and an in-flight counter), with turnkey OTLP export behind the `otlp` feature.

Use `TelemetryLayer::new()` to install tracing and metrics together. Register
the same layer as a session observer to record server session duration.
The `client` feature adds `ClientTelemetry` for outbound requests.

Select `otlp-http` for HTTP/protobuf or `otlp-grpc` for gRPC. With `otlp`
both transports are available and HTTP/protobuf is the default. Keep the
guard returned by `init_otlp` alive until shutdown.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## License

MIT
