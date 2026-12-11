# turbomcp-ext-apps

MCP Apps (`io.modelcontextprotocol/ui`) support for TurboMCP v4.

The extension carries UI metadata on tools and `ui://` resources, gates
app-only tools on the client's negotiated MIME support, and serves HTML UI
resources through ordinary `resources/read`. It deliberately does not
implement the host/iframe `postMessage` protocol.

## Features

- `server` (default): `AppsExtension`, `UiResource`, CSP/permission metadata,
  and capability-gated tool/resource transforms.
- `client`: `declare`, `server_supports_apps`, and typed tool/resource
  `_meta.ui` readers.

## Server

Tools declare their UI directly; no dependency on the extension's typed
metadata is needed in the handler:

```rust,ignore
#[tool(ui = "ui://weather/dashboard", visibility(model, app))]
async fn weather(&self, city: String) -> McpResult<String> {
    Ok(format!("{city}: sunny"))
}
```

A resource uses the typed builder, which is the resource-side macro-free
equivalent: `UiResource::html(...)` followed by `.with_csp(...)`,
`.with_permissions(...)`, `.with_domain(...)`, or `.with_prefers_border(...)`.
The extension serves the result:

```rust,ignore
let app = UiResource::html(
    "ui://weather/dashboard",
    "Weather",
    "<!doctype html><html><body>Weather</body></html>",
)?
.with_csp(UiCsp::new().connect_domains(["https://api.example.com"]));

let extension = AppsExtension::new().with_resource(app);
```

HTML resources must be non-empty UTF-8 HTML5 documents with an HTML5 doctype;
blob construction validates the decoded bytes without re-encoding them.
Constructors return `AppsError`; `AppsExtension::try_with_resource` validates
resources assembled through public fields. The host remains responsible for
the iframe/CSP sandbox and the `ui/*` postMessage dialect.
