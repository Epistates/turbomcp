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
