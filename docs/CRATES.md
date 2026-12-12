# Standalone v4 consumers

Run `just consumers` to compile these expressions in separate Cargo projects.
Each project renames its only direct dependency to `sdk`. A named feature
disables defaults and enables just that feature. The command prints the
number of distinct normal dependencies resolved on your host, excluding
the consumer and SDK package. This measures dependency count, not binary size.
Run `just feature-contract` for specific dependency exclusions.

| Package | Features | Rust expression |
| --- | --- | --- |
| turbomcp-core | default | `sdk::ProtocolVersion::LATEST` |
| turbomcp-protocol | default | `sdk::neutral::CompleteResult::new(Vec::new())` |
| turbomcp-service | default | `sdk::memory::pair()` |
| turbomcp-server | default | `sdk::ServerConfig::new()` |
| turbomcp-client | default | `sdk::ClientBuilder::new("demo", "1")` |
| turbomcp-auth | default | `sdk::ResourceMetadata::new("https://api.example/mcp", ["https://id.example"])` |
| turbomcp-transport-http | default | `sdk::HttpConfig::new()` |
| turbomcp-telemetry | default | `sdk::TraceContextLayer::new()` |
| turbomcp-ext-tasks | default | `sdk::TasksExtension::new()` |
| turbomcp-ext-apps | default | `sdk::AppsExtension::new()` |
| turbomcp-ext-skills | default | `sdk::SkillCatalog::builder()` |
| turbomcp-ext-events | default | `sdk::EventsExtension::builder()` |
| turbomcp-proxy | default | `sdk::Upstream::stdio("demo", ["--stdio"])` |
| turbomcp | client | `sdk::client::ClientBuilder::new("demo", "1")` |
| turbomcp | proxy | `sdk::proxy::Upstream::stdio("demo", ["--stdio"])` |
| turbomcp | ext-tasks | `sdk::ext_tasks::TasksExtension::new()` |
| turbomcp | ext-apps | `sdk::apps::AppsExtension::new()` |
| turbomcp | ext-apps-client | `sdk::apps::declare(sdk::client::ClientBuilder::new("demo", "1"))` |
| turbomcp | ext-skills | `sdk::skills::SkillCatalog::builder()` |
| turbomcp | ext-skills-client | `sdk::skills::declare(sdk::client::ClientBuilder::new("demo", "1"), true)` |
| turbomcp | ext-events | `sdk::events::EventsExtension::builder()` |
| turbomcp | ext-events-client | `sdk::events::EventsClient::new()` |

The [renamed server fixture](../crates/turbomcp/tests/renamed_dependency/src/lib.rs)
exercises `turbomcp-macros` through the facade with only `server` enabled.
The CLI has a binary entry point. Run `cargo run --locked -p turbomcp-cli -- --help`
to inspect its commands.
