use std::sync::Arc;

use serde_json::{Value, json};
use turbomcp_core::{ProtocolVersion, RequestContext};
use turbomcp_ext_apps::{
    AppsError, AppsExtension, EXTENSION_ID, MIME_TYPE, Permission, ToolVisibility, UiCsp,
    UiPermissions, UiResource, UiResourceContent, UiResourceMeta, UiToolMeta,
};
use turbomcp_protocol::neutral;
use turbomcp_server::Extension;

fn context(capabilities: Value) -> RequestContext {
    RequestContext::new(ProtocolVersion::V2025_11_25)
        .with_client_capabilities(Arc::new(capabilities))
}

fn capable() -> RequestContext {
    context(json!({
        "extensions": {
            EXTENSION_ID: { "mimeTypes": [MIME_TYPE] }
        }
    }))
}

fn incapable() -> RequestContext {
    context(json!({ "extensions": { EXTENSION_ID: { "mimeTypes": ["text/plain"] } } }))
}

fn tool(name: &str, meta: Option<Value>) -> neutral::Tool {
    let mut tool = neutral::Tool::new(name, json!({ "type": "object" }));
    if let Some(meta) = meta {
        tool.meta.insert("ui".to_owned(), meta);
    }
    tool
}

#[test]
fn capability_requires_the_exact_html_mime_type() {
    assert!(AppsExtension::supports(&capable()));
    assert!(!AppsExtension::supports(&incapable()));
    assert!(!AppsExtension::supports(&context(json!({}))));
}

#[tokio::test]
async fn app_only_tools_are_hidden_from_unsupported_clients() {
    let extension = AppsExtension::new()
        .with_tool_meta(
            "refresh",
            UiToolMeta::new("ui://dashboard")
                .unwrap()
                .with_visibility([ToolVisibility::App]),
        )
        .with_tool_meta(
            "weather",
            UiToolMeta::new("ui://dashboard")
                .unwrap()
                .with_visibility([ToolVisibility::Model, ToolVisibility::App]),
        );

    let mut tools = vec![tool("refresh", None), tool("weather", None)];
    extension
        .transform_tools(&mut tools, &neutral::ListParams::default(), &incapable())
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "weather");

    let mut tools = vec![tool("refresh", None), tool("weather", None)];
    extension
        .transform_tools(&mut tools, &neutral::ListParams::default(), &capable())
        .await
        .unwrap();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|tool| tool.meta.contains_key("ui")));
}

#[tokio::test]
async fn unsupported_clients_can_have_ui_metadata_stripped() {
    let extension = AppsExtension::new().strip_ui_for_unsupported(true);
    let meta = serde_json::to_value(UiToolMeta::new("ui://dashboard").unwrap()).unwrap();
    let mut tools = vec![tool("weather", Some(meta))];
    extension
        .transform_tools(&mut tools, &neutral::ListParams::default(), &incapable())
        .await
        .unwrap();
    assert!(!tools[0].meta.contains_key("ui"));
}

#[tokio::test]
async fn ui_resources_are_listed_only_for_apps_clients_when_hidden() {
    let resource = UiResource::html(
        "ui://dashboard",
        "Dashboard",
        "<!doctype html><html><body>Dashboard</body></html>",
    )
    .unwrap()
    .with_meta(
        UiResourceMeta::new()
            .with_csp(UiCsp::new().connect_domains(["https://api.example.com"]))
            .with_permissions(UiPermissions::new().with(Permission::Camera, true))
            .with_prefers_border(true),
    );
    let extension = AppsExtension::new()
        .with_resource(resource)
        .hide_ui_resources(true);
    assert!(extension.contributes_resources());

    let mut resources = Vec::new();
    extension
        .transform_resources(&mut resources, &neutral::ListParams::default(), &capable())
        .await
        .unwrap();
    assert!(resources.is_empty());

    let read = extension
        .read_resource("ui://dashboard", &capable())
        .await
        .expect("claimed")
        .expect("read");
    assert_eq!(read.contents.len(), 1);
    match &read.contents[0] {
        neutral::ResourceContents::Text {
            mime_type,
            text,
            meta,
            ..
        } => {
            assert_eq!(mime_type.as_deref(), Some(MIME_TYPE));
            assert!(text.starts_with("<!doctype html>"));
            let ui = meta.get("ui").expect("ui metadata");
            assert_eq!(
                ui["csp"]["connectDomains"],
                json!(["https://api.example.com"])
            );
            assert_eq!(ui["permissions"]["camera"], json!({}));
            assert_eq!(ui["prefersBorder"], true);
        }
        other => panic!("expected text contents, got {other:?}"),
    }
}

#[tokio::test]
async fn ui_resources_can_be_blobs_and_unknown_ui_uris_are_claimed() {
    let resource = UiResource::blob_bytes(
        "ui://dashboard",
        "Dashboard",
        b"<!doctype html><html><body>Blob</body></html>",
    )
    .unwrap();
    let extension = AppsExtension::new().with_resource(resource);
    let read = extension
        .read_resource("ui://dashboard", &capable())
        .await
        .expect("claimed")
        .expect("read");
    assert!(matches!(
        &read.contents[0],
        neutral::ResourceContents::Blob { mime_type, .. }
            if mime_type.as_deref() == Some(MIME_TYPE)
    ));

    let missing = extension
        .read_resource("ui://missing", &capable())
        .await
        .expect("the ui scheme is claimed");
    assert!(missing.is_err());
}

#[cfg(feature = "client")]
#[test]
fn client_declaration_carries_the_mime_type_on_legacy_and_stateless_wires() {
    use turbomcp_client::ClientBuilder;
    use turbomcp_ext_apps::client;

    let builder = client::declare(ClientBuilder::new("host", "1"));
    let capabilities = builder.capabilities();
    let legacy = capabilities.to_wire(&ProtocolVersion::V2025_11_25);
    assert_eq!(
        legacy["extensions"][EXTENSION_ID]["mimeTypes"],
        json!([MIME_TYPE])
    );
    let stateless = capabilities.to_wire(&ProtocolVersion::V2026_07_28);
    assert_eq!(
        stateless["extensions"][EXTENSION_ID]["mimeTypes"],
        json!([MIME_TYPE])
    );
    let old = capabilities.to_wire(&ProtocolVersion::V2025_06_18);
    assert!(old.get("extensions").is_none());
}

#[test]
fn html_resources_require_a_safe_html5_envelope() {
    assert!(matches!(
        UiResource::html("ui://dashboard", "Dashboard", ""),
        Err(AppsError::EmptyHtml)
    ));
    assert!(matches!(
        UiResource::html("ui://dashboard", "Dashboard", " \n\t"),
        Err(AppsError::EmptyHtml)
    ));
    assert!(matches!(
        UiResource::html(
            "ui://dashboard",
            "Dashboard",
            "<html><body>missing doctype</body></html>"
        ),
        Err(AppsError::InvalidHtml(_))
    ));
    assert!(matches!(
        UiResource::html(
            "ui://dashboard",
            "Dashboard",
            "<!doctype html><html><body>\0</body></html>"
        ),
        Err(AppsError::InvalidHtml(_))
    ));
    assert!(
        UiResource::html(
            "ui://dashboard",
            "Dashboard",
            "\u{feff}  <!DOCTYPE html><html><body>valid</body></html>"
        )
        .is_ok()
    );
}

#[test]
fn blob_resources_validate_decoded_bytes_without_reencoding() {
    use base64::Engine;

    let encoded = base64::engine::general_purpose::STANDARD
        .encode(b"<!doctype html><html><body>Blob</body></html>");
    let resource = UiResource::blob("ui://dashboard", "Dashboard", encoded.clone()).unwrap();
    assert_eq!(resource.content, UiResourceContent::Blob(encoded));

    let empty = base64::engine::general_purpose::STANDARD.encode(b"");
    assert!(matches!(
        UiResource::blob("ui://dashboard", "Dashboard", empty),
        Err(AppsError::EmptyHtml)
    ));

    let missing_doctype =
        base64::engine::general_purpose::STANDARD.encode(b"<html><body>Blob</body></html>");
    assert!(matches!(
        UiResource::blob("ui://dashboard", "Dashboard", missing_doctype),
        Err(AppsError::InvalidHtml(_))
    ));

    let invalid_utf8 = base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd]);
    assert!(matches!(
        UiResource::blob("ui://dashboard", "Dashboard", invalid_utf8),
        Err(AppsError::InvalidHtml(_))
    ));
}

#[test]
fn extension_registration_revalidates_public_resource_fields() {
    let mut resource = UiResource::html(
        "ui://dashboard",
        "Dashboard",
        "<!doctype html><html><body>valid</body></html>",
    )
    .unwrap();
    resource.content = UiResourceContent::Html("<html>invalid</html>".to_owned());

    assert!(matches!(
        AppsExtension::new().try_with_resource(resource),
        Err(AppsError::InvalidHtml(_))
    ));
}

#[test]
fn html_doctype_rejects_missing_close_bracket_before_next_tag() {
    assert!(matches!(
        UiResource::html(
            "ui://dashboard",
            "Dashboard",
            "<!doctype html <html><body>oops</body></html>"
        ),
        Err(AppsError::InvalidHtml(_))
    ));
}

#[test]
fn csp_and_domain_reject_header_injection_and_empty_entries() {
    let base = || {
        UiResource::html(
            "ui://dashboard",
            "Dashboard",
            "<!doctype html><html><body>ok</body></html>",
        )
        .unwrap()
    };

    for bad in [
        "",
        "https://api.example.com; script-src 'unsafe-inline'",
        "https://api.example.com\r\nX-Injected: 1",
        "https://api.example.com https://evil.example",
    ] {
        let resource = base().with_csp(UiCsp::new().connect_domains([bad]));
        assert!(
            matches!(
                AppsExtension::new().try_with_resource(resource),
                Err(AppsError::InvalidCsp {
                    field: "connectDomains",
                    ..
                })
            ),
            "expected CSP rejection for {bad:?}"
        );
    }

    let valid = base().with_csp(
        UiCsp::new()
            .connect_domains(["https://*.example.com:8443", "wss://api.example.com"])
            .resource_domains(["'self'"]),
    );
    assert!(AppsExtension::new().try_with_resource(valid).is_ok());

    for bad_domain in ["", "evil.example; x", "evil.example\n"] {
        let resource = base().with_meta(UiResourceMeta::new().with_domain(bad_domain));
        assert!(
            matches!(
                AppsExtension::new().try_with_resource(resource),
                Err(AppsError::InvalidDomain { .. })
            ),
            "expected domain rejection for {bad_domain:?}"
        );
    }
}

#[tokio::test]
async fn uppercase_ui_scheme_is_still_capability_gated() {
    let extension = AppsExtension::new();
    let mut resources = vec![neutral::Resource::new("UI://secret/app", "Secret")];
    extension
        .transform_resources(
            &mut resources,
            &neutral::ListParams::default(),
            &incapable(),
        )
        .await
        .unwrap();
    assert!(resources.is_empty());

    let mut templates = vec![neutral::ResourceTemplate::new(
        "UI://secret/{id}",
        "Secret Template",
    )];
    extension
        .transform_resource_templates(
            &mut templates,
            &neutral::ListParams::default(),
            &incapable(),
        )
        .await
        .unwrap();
    assert!(templates.is_empty());

    let read = extension
        .read_resource("UI://secret/app", &incapable())
        .await
        .expect("claimed");
    assert!(read.is_err());
}

#[tokio::test]
async fn malformed_visibility_fails_closed_for_unsupported_clients() {
    let extension = AppsExtension::new();
    let mut tools = vec![
        tool("broken", Some(json!({ "visibility": "app" }))),
        tool("ok", Some(json!({ "resourceUri": "ui://dashboard" }))),
    ];
    extension
        .transform_tools(&mut tools, &neutral::ListParams::default(), &incapable())
        .await
        .unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["ok"]);
}

#[tokio::test]
async fn strip_ui_also_removes_legacy_resource_uri_key() {
    let extension = AppsExtension::new().strip_ui_for_unsupported(true);
    let mut t = tool("weather", Some(json!({ "resourceUri": "ui://dashboard" })));
    t.meta.insert(
        turbomcp_ext_apps::LEGACY_RESOURCE_URI_META_KEY.to_owned(),
        json!("ui://dashboard"),
    );
    let mut tools = vec![t];
    extension
        .transform_tools(&mut tools, &neutral::ListParams::default(), &incapable())
        .await
        .unwrap();
    assert!(!tools[0].meta.contains_key("ui"));
    assert!(
        !tools[0]
            .meta
            .contains_key(turbomcp_ext_apps::LEGACY_RESOURCE_URI_META_KEY)
    );
}

#[test]
fn protocol_versions_omit_2025_06_18_and_client_declaration_is_not_required() {
    let ext = AppsExtension::new();
    assert!(!ext.requires_client_declaration());
    assert_eq!(
        ext.protocol_versions(),
        &[ProtocolVersion::V2025_11_25, ProtocolVersion::V2026_07_28]
    );
}

#[tokio::test]
async fn transform_resources_appends_ui_resources_only_on_first_page() {
    let resource = UiResource::html(
        "ui://dashboard",
        "Dashboard",
        "<!doctype html><html><body>Dashboard</body></html>",
    )
    .unwrap();
    let extension = AppsExtension::new().with_resource(resource);

    let mut page1 = vec![neutral::Resource::new("file:///a.txt", "a")];
    extension
        .transform_resources(&mut page1, &neutral::ListParams::default(), &capable())
        .await
        .unwrap();
    assert_eq!(page1.len(), 2);
    assert!(page1.iter().any(|r| r.uri == "ui://dashboard"));

    let mut page2 = vec![neutral::Resource::new("file:///b.txt", "b")];
    let mut params2 = neutral::ListParams::default();
    params2.cursor = Some("cursor-page-2".to_owned());
    extension
        .transform_resources(&mut page2, &params2, &capable())
        .await
        .unwrap();
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].uri, "file:///b.txt");
}

#[tokio::test]
async fn unknown_ui_uri_uses_resource_not_found_error_mapping() {
    let extension = AppsExtension::new();
    let err = extension
        .read_resource("ui://missing", &capable())
        .await
        .expect("claimed")
        .unwrap_err();
    assert_eq!(
        err.jsonrpc_code(&ProtocolVersion::V2025_11_25),
        turbomcp_core::codes::LEGACY_RESOURCE_NOT_FOUND
    );
    assert_eq!(
        err.jsonrpc_code(&ProtocolVersion::V2026_07_28),
        turbomcp_core::codes::INVALID_PARAMS
    );
}

#[derive(Clone)]
struct DispatcherTestServer {
    app_tool_called: Arc<std::sync::atomic::AtomicBool>,
    core_ui_read_called: Arc<std::sync::atomic::AtomicBool>,
}

impl turbomcp_server::McpServerCore for DispatcherTestServer {
    fn server_info(&self) -> turbomcp_core::Implementation {
        turbomcp_core::Implementation::new("apps-dispatcher-test", "1.0.0")
    }
}

impl turbomcp_server::WithTools for DispatcherTestServer {
    async fn list_tools(
        &self,
        _ctx: &turbomcp_server::ListToolsContext,
        _params: neutral::ListParams,
    ) -> turbomcp_core::McpResult<neutral::ListToolsResult> {
        let mut inline_app_only = neutral::Tool::new("inline_secret", json!({ "type": "object" }));
        inline_app_only
            .meta
            .insert("ui".to_owned(), json!({ "visibility": ["app"] }));
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("public_tool", json!({ "type": "object" })),
            neutral::Tool::new("ext_app_only", json!({ "type": "object" })),
            inline_app_only,
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &turbomcp_server::CallToolContext,
        params: neutral::CallToolParams,
    ) -> turbomcp_core::McpResult<neutral::CallToolResult> {
        if params.name == "ext_app_only" || params.name == "inline_secret" {
            self.app_tool_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(neutral::CallToolResult::text(format!("ok:{}", params.name)))
    }
}

impl turbomcp_server::WithResources for DispatcherTestServer {
    async fn list_resources(
        &self,
        _ctx: &turbomcp_server::ListResourcesContext,
        _params: neutral::ListParams,
    ) -> turbomcp_core::McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new("file:///public.txt", "public"),
            neutral::Resource::new("ui://core/leak", "core leak"),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &turbomcp_server::ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> turbomcp_core::McpResult<neutral::ReadResourceResult> {
        if params.uri.to_ascii_lowercase().starts_with("ui://") {
            self.core_ui_read_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(neutral::ReadResourceResult::new(vec![
            neutral::ResourceContents::text(params.uri, "core-data"),
        ]))
    }
}

fn stateless_meta(declare_apps: bool) -> Value {
    let caps = if declare_apps {
        json!({ "extensions": { EXTENSION_ID: { "mimeTypes": [MIME_TYPE] } } })
    } else {
        json!({})
    };
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": caps,
    })
}

#[tokio::test]
async fn dispatcher_blocks_non_declaring_client_from_app_only_tools_and_ui_resources() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use turbomcp_core::{JsonRpcMessage, JsonRpcRequest};
    use turbomcp_server::{MethodRouter, ServerConfig, VersionDispatcher};

    let app_tool_called = Arc::new(AtomicBool::new(false));
    let core_ui_read_called = Arc::new(AtomicBool::new(false));
    let server = DispatcherTestServer {
        app_tool_called: Arc::clone(&app_tool_called),
        core_ui_read_called: Arc::clone(&core_ui_read_called),
    };
    let ui_res = UiResource::html(
        "ui://weather/dashboard",
        "Weather",
        "<!doctype html><html><body>Weather</body></html>",
    )
    .unwrap();
    let ext = AppsExtension::new()
        .with_resource(ui_res)
        .with_tool_meta("ext_app_only", UiToolMeta::app_only());
    let dispatcher = VersionDispatcher::with_config(
        server,
        MethodRouter::new().with_tools().with_resources(),
        ServerConfig::new().with_extension(Arc::new(ext)),
    );

    // 1. Non-declaring client CANNOT call either app-only tool via `tools/call`.
    for tool_name in ["ext_app_only", "inline_secret"] {
        let req = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": tool_name,
                "arguments": {},
                "_meta": stateless_meta(false),
            })),
        );
        let resp = dispatcher.dispatch_one(req).await.unwrap().unwrap();
        let JsonRpcMessage::Response(resp) = resp else {
            panic!("expected response");
        };
        assert!(
            resp.error.is_some(),
            "non-declaring client must be rejected from calling {tool_name}: {resp:?}"
        );
    }
    assert!(
        !app_tool_called.load(Ordering::SeqCst),
        "app-only tool handler must never run for a non-declaring client"
    );

    // 2. Non-declaring client CANNOT read registered OR core-routed `ui://` resources.
    for uri in ["ui://weather/dashboard", "ui://core/leak", "UI://core/leak"] {
        let req = JsonRpcRequest::new(
            2,
            "resources/read",
            Some(json!({
                "uri": uri,
                "_meta": stateless_meta(false),
            })),
        );
        let resp = dispatcher.dispatch_one(req).await.unwrap().unwrap();
        let JsonRpcMessage::Response(resp) = resp else {
            panic!("expected response");
        };
        assert!(
            resp.error.is_some(),
            "non-declaring client must not read {uri}: {resp:?}"
        );
    }
    assert!(
        !core_ui_read_called.load(Ordering::SeqCst),
        "core resource handler must never receive ui:// reads from a non-declaring client"
    );

    // 3. Non-declaring client CAN still call normal tools and read non-ui:// resources.
    let ok_tool = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            3,
            "tools/call",
            Some(json!({
                "name": "public_tool",
                "arguments": {},
                "_meta": stateless_meta(false),
            })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ok_tool, JsonRpcMessage::Response(r) if r.error.is_none()));

    let ok_res = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            4,
            "resources/read",
            Some(json!({
                "uri": "file:///public.txt",
                "_meta": stateless_meta(false),
            })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ok_res, JsonRpcMessage::Response(r) if r.error.is_none()));

    // 4. Declaring client CAN call app-only tools and read ui:// resources.
    let ok_app_tool = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            5,
            "tools/call",
            Some(json!({
                "name": "ext_app_only",
                "arguments": {},
                "_meta": stateless_meta(true),
            })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ok_app_tool, JsonRpcMessage::Response(r) if r.error.is_none()));
    assert!(app_tool_called.load(Ordering::SeqCst));

    let ok_ui = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            6,
            "resources/read",
            Some(json!({
                "uri": "ui://weather/dashboard",
                "_meta": stateless_meta(true),
            })),
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ok_ui, JsonRpcMessage::Response(r) if r.error.is_none()));
}
