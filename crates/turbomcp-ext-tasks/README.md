# turbomcp-ext-tasks

The TurboMCP v4 Tasks extension (`io.modelcontextprotocol/tasks`, SEP-2663): `resultType: "task"` call augmentation, `tasks/get|update|cancel`, in-execution `input_required`, and `notifications/tasks` over `subscriptions/listen`.

Enable `ext-tasks` on the facade and register
`turbomcp::ext_tasks::TasksExtension::new()` with `with_extension` inside an
`Arc`. The default policy uses the tool's task support marker. Clients that
omit the extension capability can still invoke optional tasks synchronously.
Required tasks return `-32021` to those clients.

The default five-minute TTL applies to finished tasks. Set
`with_max_run_ms(Some(...))` to bound execution time separately. Running
tasks have no time limit by default.

The bundled store limits serialized payloads to 16 MiB per task, 32 MiB
per account and 256 MiB overall by default. Results, errors, status messages,
pending input and input keys share these limits. An update that cannot fit
leaves existing state intact. A completion may evict the same account's
oldest settled tasks. If it still cannot fit, the task fails. The byte limits
exclude indexes, metadata and copies returned to callers. Custom backends
provide their own storage policy.

Part of [TurboMCP](https://github.com/Epistates/turbomcp), a Rust SDK for the
[Model Context Protocol](https://modelcontextprotocol.io). Most users should
depend on the [`turbomcp`](https://crates.io/crates/turbomcp) facade, which
re-exports this crate's surface behind one dependency and its feature flags.

## License

MIT
