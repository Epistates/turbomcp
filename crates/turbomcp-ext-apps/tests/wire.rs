use serde_json::json;
use turbomcp_ext_apps::{
    Permission, ToolVisibility, UiCsp, UiPermissions, UiResourceMeta, UiToolMeta,
};

#[test]
fn tool_metadata_uses_the_stable_wire_shape() {
    let meta = UiToolMeta::new("ui://weather/dashboard")
        .unwrap()
        .with_visibility([ToolVisibility::App]);
    assert_eq!(
        serde_json::to_value(&meta).unwrap(),
        json!({ "resourceUri": "ui://weather/dashboard", "visibility": ["app"] })
    );
    assert!(meta.is_app_only());

    let both = UiToolMeta::new("ui://weather/dashboard").unwrap();
    assert!(both.allows_model());
    assert!(both.allows_app());
    assert_eq!(
        serde_json::to_value(both).unwrap(),
        json!({ "resourceUri": "ui://weather/dashboard" })
    );
}

#[test]
fn csp_and_permissions_omit_empty_values() {
    let csp = UiCsp::new()
        .connect_domains(["https://api.example.com"])
        .frame_domains(["https://frames.example.com"]);
    assert_eq!(
        serde_json::to_value(csp).unwrap(),
        json!({
            "connectDomains": ["https://api.example.com"],
            "frameDomains": ["https://frames.example.com"]
        })
    );

    let permissions = UiPermissions::new()
        .with(Permission::Camera, true)
        .with(Permission::ClipboardWrite, true);
    assert_eq!(
        serde_json::to_value(permissions).unwrap(),
        json!({ "camera": {}, "clipboardWrite": {} })
    );
}

#[test]
fn resource_metadata_uses_camel_case_and_empty_permission_objects() {
    let meta = UiResourceMeta::new()
        .with_csp(
            UiCsp::new()
                .connect_domains(["https://api.example.com"])
                .resource_domains(["https://cdn.example.com"]),
        )
        .with_permissions(UiPermissions::new().with(Permission::Geolocation, true))
        .with_domain("abc.claudemcpcontent.com")
        .with_prefers_border(true);
    assert_eq!(
        serde_json::to_value(meta).unwrap(),
        json!({
            "csp": {
                "connectDomains": ["https://api.example.com"],
                "resourceDomains": ["https://cdn.example.com"]
            },
            "permissions": { "geolocation": {} },
            "domain": "abc.claudemcpcontent.com",
            "prefersBorder": true
        })
    );
}

#[test]
fn ui_uri_validation_rejects_empty_whitespace_control_and_traversal() {
    for bad in [
        "http://example.com",
        "ui://",
        "ui://app with spaces",
        "ui://app\r\nheader",
        "ui://app/../secret",
        "UI://weather/dashboard",
    ] {
        assert!(
            matches!(
                UiToolMeta::new(bad),
                Err(turbomcp_ext_apps::AppsError::InvalidResourceUri(_))
            ),
            "expected rejection for {bad:?}"
        );
    }
    assert!(UiToolMeta::new("ui://weather/dashboard").is_ok());
    assert!(UiToolMeta::new("ui://dashboard?v=1#top").is_ok());
}

#[test]
fn app_only_constructor_omits_resource_uri() {
    let meta = UiToolMeta::app_only();
    assert!(meta.is_app_only());
    assert!(!meta.allows_model());
    assert!(meta.allows_app());
    assert_eq!(meta.resource_uri, None);
    assert_eq!(
        serde_json::to_value(&meta).unwrap(),
        json!({ "visibility": ["app"] })
    );
}

#[test]
fn ui_uri_validation_rejects_percent_encoded_traversal_and_separators() {
    for bad in [
        "ui://app/%2e%2e/secret",
        "ui://app/%2E%2E/secret",
        "ui://app/%2e/current",
        "ui://app/.",
        "ui://app/foo%2fbar",
        "ui://app/foo%5cbar",
        "ui://app/foo%00bar",
        "ui://app/bad%2",
        "ui://app/bad%ZZ",
    ] {
        assert!(
            matches!(
                UiToolMeta::new(bad),
                Err(turbomcp_ext_apps::AppsError::InvalidResourceUri(_))
            ),
            "expected percent-decoded rejection for {bad:?}"
        );
    }
    assert!(UiToolMeta::new("ui://weather/my%20dashboard").is_ok());
}

#[test]
fn csp_validation_and_header_synthesis_enforce_strict_origins() {
    for unsafe_entry in [
        "*",
        "https://*",
        "*.com",
        "'unsafe-inline'",
        "'unsafe-eval'",
        "'unsafe-hashes'",
        "data:",
        "data:text/html,hi",
        "javascript:",
        "javascript:alert(1)",
        "http://api.example.com",
        "ws://api.example.com",
        "blob:https://api.example.com",
        "https:",
    ] {
        let csp = UiCsp::new().connect_domains([unsafe_entry]);
        assert!(
            csp.validate().is_err(),
            "expected CSP rejection for {unsafe_entry:?}"
        );
        assert!(
            csp.to_csp_header().is_err(),
            "expected to_csp_header rejection for {unsafe_entry:?}"
        );
    }

    let empty = UiCsp::new().to_csp_header().unwrap();
    assert_eq!(
        empty,
        "default-src 'none'; base-uri 'none'; connect-src 'none'; frame-src 'none'; object-src 'none'"
    );

    let full = UiCsp::new()
        .connect_domains(["https://api.example.com", "wss://rt.example.com:8443"])
        .resource_domains(["https://cdn.example.com", "*.static.example.com"])
        .frame_domains(["https://frames.example.com"])
        .base_uri_domains(["https://app.example.com"])
        .to_csp_header()
        .unwrap();
    assert!(full.contains("default-src 'none'"));
    assert!(full.contains("base-uri https://app.example.com"));
    assert!(full.contains("connect-src https://api.example.com wss://rt.example.com:8443"));
    assert!(full.contains("frame-src https://frames.example.com"));
    assert!(full.contains("script-src https://cdn.example.com *.static.example.com"));
    assert!(full.contains("style-src https://cdn.example.com *.static.example.com"));
    assert!(full.contains("object-src 'none'"));
}
