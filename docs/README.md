# v4 documentation

The current release is 4.0.0. It
supports three protocol revisions on the server and five on the typed
client. It includes stdio and
Streamable HTTP (with WebSocket as a route on the same endpoint), OAuth on both
sides, telemetry, Tasks, Server Cards, and the gateway (`turbomcp-proxy`, and
the `turbomcp` command) that serves remote MCP servers beside local tools.
There is no OpenAPI adapter. Tasks is the extension in the `4.0` GA scope.
Apps, Skills, and Events are implemented behind `ext-apps`, `ext-skills`, and
`ext-events` (plus their `-client` halves), but remain outside the GA promise
until their release gates pass. See the [roadmap](../ROADMAP.md).

- [Quickstart and package map](../README.md)
- [Standalone consumers and dependency counts](CRATES.md)
- [Deployment, limits, auth, and migration](DEPLOYMENT.md)
- [v3 migration](../crates/turbomcp/MIGRATION.md)
- [Contributor commands](../CONTRIBUTING.md)
- [Versioning and public API policy](../VERSIONING.md)
- [Security reporting](../SECURITY.md)
- [Pre-release audit and verification](RC2_AUDIT.md)
- [Historical beta review and measurements](RELEASE_REVIEW.md)
- [Critical test coverage and limits](TESTING.md)
- [Measured performance, and how to reproduce it](PERFORMANCE.md)
- [Actual benchmark targets and methodology](../benches/README.md)
- [Release checklist](../scripts/RELEASE_CHECKLIST.md)
