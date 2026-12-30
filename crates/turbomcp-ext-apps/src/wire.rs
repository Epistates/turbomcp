//! Typed MCP Apps metadata (`io.modelcontextprotocol/ui`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::AppsError;

/// The stable MCP Apps extension identifier.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/ui";

/// The required MIME type for an HTML UI resource.
pub const MIME_TYPE: &str = "text/html;profile=mcp-app";

/// Deprecated flat tool metadata key, retained for opt-in dual emission.
pub const LEGACY_RESOURCE_URI_META_KEY: &str = "ui/resourceUri";

/// Who may use a tool, as declared by `_meta.ui.visibility`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolVisibility {
    /// The agent/model may see and call the tool.
    Model,
    /// An app from the declaring server may call the tool.
    App,
}

/// `_meta.ui` on a tool definition (`McpUiToolMeta`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiToolMeta {
    /// URI of the UI resource that renders this tool's result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_uri: Option<String>,
    /// Visibility; omitted means both `model` and `app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Vec<ToolVisibility>>,
}

impl UiToolMeta {
    /// Metadata pointing at `resource_uri`.
    ///
    /// # Errors
    /// [`AppsError::InvalidResourceUri`] unless the URI starts with `ui://`.
    pub fn new(resource_uri: impl Into<String>) -> Result<Self, AppsError> {
        let resource_uri = resource_uri.into();
        validate_ui_uri(&resource_uri)?;
        Ok(Self {
            resource_uri: Some(resource_uri),
            visibility: None,
        })
    }

    /// Set the audiences that may use the tool.
    #[must_use]
    pub fn with_visibility(mut self, visibility: impl IntoIterator<Item = ToolVisibility>) -> Self {
        self.visibility = Some(visibility.into_iter().collect());
        self
    }

    /// Whether the model may see this tool. Omitted visibility means both.
    #[must_use]
    pub fn allows_model(&self) -> bool {
        self.visibility
            .as_ref()
            .is_none_or(|visibility| visibility.contains(&ToolVisibility::Model))
    }

    /// Whether an app may call this tool. Omitted visibility means both.
    #[must_use]
    pub fn allows_app(&self) -> bool {
        self.visibility
            .as_ref()
            .is_none_or(|visibility| visibility.contains(&ToolVisibility::App))
    }

    /// Whether this tool is intended only for an app, not the model.
    #[must_use]
    pub fn is_app_only(&self) -> bool {
        !self.allows_model() && self.allows_app()
    }

    /// Add this metadata under the tool's `_meta.ui` key.
    ///
    /// # Errors
    /// Returns a serialization error if the metadata cannot be represented as
    /// JSON.
    pub fn write_to(&self, meta: &mut Map<String, Value>) -> Result<(), serde_json::Error> {
        meta.insert("ui".to_owned(), serde_json::to_value(self)?);
        Ok(())
    }
}

/// Content Security Policy origins requested by a UI resource.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiCsp {
    /// Origins the UI may contact (fetch/XHR/WebSocket).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connect_domains: Vec<String>,
    /// Origins for static resources (scripts, images, styles, fonts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_domains: Vec<String>,
    /// Origins the UI may embed in nested frames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_domains: Vec<String>,
    /// Origins permitted in the document's base URI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_uri_domains: Vec<String>,
}

impl UiCsp {
    /// An empty policy. The host applies its restrictive default.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `connect-src` origins.
    #[must_use]
    pub fn connect_domains(mut self, domains: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.connect_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Set static-resource origins.
    #[must_use]
    pub fn resource_domains(
        mut self,
        domains: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.resource_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Set nested-frame origins.
    #[must_use]
    pub fn frame_domains(mut self, domains: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.frame_domains = domains.into_iter().map(Into::into).collect();
        self
    }

    /// Set permitted base URIs.
    #[must_use]
    pub fn base_uri_domains(
        mut self,
        domains: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.base_uri_domains = domains.into_iter().map(Into::into).collect();
        self
    }
}

/// Browser capabilities a UI requests from its host.
///
/// Each `true` serializes as the empty object required by the extension; a
/// `false` is omitted. Hosts may grant none, some, or all of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiPermissions {
    /// Request camera access.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        serialize_with = "serialize_empty_object",
        deserialize_with = "deserialize_empty_object"
    )]
    pub camera: bool,
    /// Request microphone access.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        serialize_with = "serialize_empty_object",
        deserialize_with = "deserialize_empty_object"
    )]
    pub microphone: bool,
    /// Request geolocation access.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        serialize_with = "serialize_empty_object",
        deserialize_with = "deserialize_empty_object"
    )]
    pub geolocation: bool,
    /// Request clipboard-write access.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        serialize_with = "serialize_empty_object",
        deserialize_with = "deserialize_empty_object"
    )]
    pub clipboard_write: bool,
}

impl UiPermissions {
    /// No permissions requested.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set every permission at once.
    #[must_use]
    pub fn with(mut self, permission: Permission, enabled: bool) -> Self {
        match permission {
            Permission::Camera => self.camera = enabled,
            Permission::Microphone => self.microphone = enabled,
            Permission::Geolocation => self.geolocation = enabled,
            Permission::ClipboardWrite => self.clipboard_write = enabled,
        }
        self
    }

    /// Whether no permission is requested.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !(self.camera || self.microphone || self.geolocation || self.clipboard_write)
    }
}

/// A browser capability named by [`UiPermissions::with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Camera access.
    Camera,
    /// Microphone access.
    Microphone,
    /// Geolocation access.
    Geolocation,
    /// Clipboard write access.
    ClipboardWrite,
}

/// `_meta.ui` on a UI resource (`UIResourceMeta`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiResourceMeta {
    /// Content Security Policy origins requested by the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<UiCsp>,
    /// Browser capabilities requested by the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<UiPermissions>,
    /// Dedicated host-dependent sandbox origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Whether the host should draw a visible boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefers_border: Option<bool>,
}

impl UiResourceMeta {
    /// Metadata with no host requests.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the requested CSP.
    #[must_use]
    pub fn with_csp(mut self, csp: UiCsp) -> Self {
        self.csp = Some(csp);
        self
    }

    /// Set the requested browser permissions.
    #[must_use]
    pub fn with_permissions(mut self, permissions: UiPermissions) -> Self {
        self.permissions = Some(permissions);
        self
    }

    /// Set the dedicated sandbox origin.
    #[must_use]
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// Set the visible-boundary preference.
    #[must_use]
    pub fn with_prefers_border(mut self, prefers_border: bool) -> Self {
        self.prefers_border = Some(prefers_border);
        self
    }

    /// Whether serializing would produce an empty object.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.csp.is_none()
            && self
                .permissions
                .as_ref()
                .is_none_or(UiPermissions::is_empty)
            && self.domain.is_none()
            && self.prefers_border.is_none()
    }

    /// Add this metadata under a resource's `_meta.ui` key.
    ///
    /// # Errors
    /// Returns a serialization error if the metadata cannot be represented as
    /// JSON.
    pub fn write_to(&self, meta: &mut Map<String, Value>) -> Result<(), serde_json::Error> {
        if !self.is_empty() {
            meta.insert("ui".to_owned(), serde_json::to_value(self)?);
        }
        Ok(())
    }
}

/// Case-insensitive `ui://` scheme check for capability gating and resource
/// ownership (RFC 3986 schemes are case-insensitive).
#[cfg(feature = "server")]
pub(crate) fn is_ui_scheme(uri: &str) -> bool {
    uri.len() >= 5 && uri.as_bytes()[..5].eq_ignore_ascii_case(b"ui://")
}

pub(crate) fn validate_ui_uri(uri: &str) -> Result<(), AppsError> {
    let Some(rest) = uri.strip_prefix("ui://") else {
        return Err(AppsError::InvalidResourceUri(uri.to_owned()));
    };
    if rest.is_empty()
        || rest.chars().any(|c| c.is_control() || c.is_whitespace())
        || rest
            .split(['?', '#'])
            .next()
            .is_some_and(|path| path.split('/').any(|seg| seg == ".."))
    {
        return Err(AppsError::InvalidResourceUri(uri.to_owned()));
    }
    Ok(())
}

#[cfg(feature = "server")]
pub(crate) fn validate_csp(csp: &UiCsp) -> Result<(), AppsError> {
    for (field, entries) in [
        ("connectDomains", csp.connect_domains.as_slice()),
        ("resourceDomains", csp.resource_domains.as_slice()),
        ("frameDomains", csp.frame_domains.as_slice()),
        ("baseUriDomains", csp.base_uri_domains.as_slice()),
    ] {
        for entry in entries {
            if entry.is_empty() {
                return Err(AppsError::InvalidCsp {
                    field,
                    value: entry.clone(),
                    reason: "entry must not be empty",
                });
            }
            if entry
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == ';')
            {
                return Err(AppsError::InvalidCsp {
                    field,
                    value: entry.clone(),
                    reason: "entry must not contain control characters, whitespace, or `;`",
                });
            }
        }
    }
    Ok(())
}

#[cfg(feature = "server")]
pub(crate) fn validate_domain(domain: &str) -> Result<(), AppsError> {
    if domain.is_empty() {
        return Err(AppsError::InvalidDomain {
            value: domain.to_owned(),
            reason: "domain must not be empty",
        });
    }
    if domain
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == ';')
    {
        return Err(AppsError::InvalidDomain {
            value: domain.to_owned(),
            reason: "domain must not contain control characters, whitespace, or `;`",
        });
    }
    Ok(())
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn serialize_empty_object<S>(_: &bool, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    use serde::ser::SerializeMap;
    serializer.serialize_map(Some(0))?.end()
}

fn deserialize_empty_object<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Object(object) if object.is_empty() => Ok(true),
        other => Err(serde::de::Error::custom(format!(
            "expected an empty permission object, got {other}"
        ))),
    }
}
