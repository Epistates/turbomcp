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
