# turbomcp-ext-apps

MCP Apps (`io.modelcontextprotocol/ui`) support for TurboMCP v4.

The extension carries UI metadata on tools and `ui://` resources, filters
app-only tools from `tools/list` based on negotiated MIME support, and serves
HTML UI resources through ordinary `resources/read`. Apply authorization to
`tools/call` separately. A client can name a tool without listing it first.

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

Build the HTML resource with `UiResource::html(...)`. Set the sandbox
origin on `UiResourceMeta` and pass it to `with_meta` before adding any
other metadata.

```rust,ignore
let app = UiResource::html(
    "ui://weather/dashboard",
    "Weather",
    "<!doctype html><html><body>Weather</body></html>",
)?
.with_meta(UiResourceMeta::new().with_domain("https://ui.example.com"))
.with_csp(UiCsp::new().connect_domains(["https://api.example.com"]));

let extension = AppsExtension::new().with_resource(app);
```

HTML resources must be non-empty UTF-8 HTML5 documents with an HTML5 doctype;
blob construction validates the decoded bytes without re-encoding them.
Constructors return `AppsError`; `AppsExtension::try_with_resource` validates
resources assembled through public fields. The host remains responsible for
the iframe/CSP sandbox and the `ui/*` postMessage dialect.
