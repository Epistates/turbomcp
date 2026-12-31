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

    /// Metadata for an app-only helper tool with no `resourceUri`.
    #[must_use]
    pub fn app_only() -> Self {
        Self {
            resource_uri: None,
            visibility: Some(vec![ToolVisibility::App]),
        }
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

    /// Validate all origin entries in this policy.
    ///
    /// # Errors
    /// [`AppsError::InvalidCsp`] when any entry is malformed or unsafe.
    pub fn validate(&self) -> Result<(), AppsError> {
        validate_csp(self)
    }

    /// Synthesize a restrictive `Content-Security-Policy` header value from
    /// this policy's validated origin lists.
    ///
    /// Empty lists fall back to `'none'`, and `default-src 'none'` +
    /// `object-src 'none'` are always emitted.
    ///
    /// # Errors
    /// [`AppsError::InvalidCsp`] when any entry fails validation.
    pub fn to_csp_header(&self) -> Result<String, AppsError> {
        validate_csp(self)?;
        let join_or_none = |entries: &[String]| -> String {
            if entries.is_empty() {
                "'none'".to_owned()
            } else {
                entries.join(" ")
            }
        };
        let mut directives = vec![
            "default-src 'none'".to_owned(),
            format!("base-uri {}", join_or_none(&self.base_uri_domains)),
            format!("connect-src {}", join_or_none(&self.connect_domains)),
            format!("frame-src {}", join_or_none(&self.frame_domains)),
        ];
        if !self.resource_domains.is_empty() {
            let res = self.resource_domains.join(" ");
            directives.push(format!("img-src {res}"));
            directives.push(format!("style-src {res}"));
            directives.push(format!("script-src {res}"));
            directives.push(format!("font-src {res}"));
            directives.push(format!("media-src {res}"));
        }
        directives.push("object-src 'none'".to_owned());
        Ok(directives.join("; "))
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

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_segment(segment: &str) -> Option<Vec<u8>> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

pub(crate) fn validate_ui_uri(uri: &str) -> Result<(), AppsError> {
    let Some(rest) = uri.strip_prefix("ui://") else {
        return Err(AppsError::InvalidResourceUri(uri.to_owned()));
    };
    if rest.is_empty() || rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppsError::InvalidResourceUri(uri.to_owned()));
    }
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    for segment in path.split('/') {
        let Some(decoded) = percent_decode_segment(segment) else {
            return Err(AppsError::InvalidResourceUri(uri.to_owned()));
        };
        if decoded == b"."
            || decoded == b".."
            || decoded
                .iter()
                .any(|&b| b == 0 || b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
        {
            return Err(AppsError::InvalidResourceUri(uri.to_owned()));
        }
    }
    Ok(())
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_valid_csp_host_port(authority: &str, require_host_not_scheme: bool) -> bool {
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        return match after {
            "" => true,
            s => s.strip_prefix(':').is_some_and(is_valid_port),
        };
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => {
            if !is_valid_port(p) {
                return false;
            }
            (h, Some(p))
        }
        None => (authority, None),
    };
    if require_host_not_scheme
        && port.is_some()
        && matches!(
            host.to_ascii_lowercase().as_str(),
            "data"
                | "javascript"
                | "vbscript"
                | "blob"
                | "about"
                | "file"
                | "http"
                | "https"
                | "ws"
                | "wss"
                | "ftp"
                | "mailto"
        )
    {
        return false;
    }
    if let Some(domain) = host.strip_prefix("*.") {
        if domain.contains('*') || !domain.contains('.') {
            return false;
        }
        return domain.split('.').all(is_valid_dns_label);
    }
    if host.contains('*') {
        return false;
    }
    host.split('.').all(is_valid_dns_label)
}

fn validate_csp_entry(field: &'static str, entry: &str) -> Result<(), AppsError> {
    let err = |reason| AppsError::InvalidCsp {
        field,
        value: entry.to_owned(),
        reason,
    };
    if entry.is_empty() {
        return Err(err("entry must not be empty"));
    }
    if entry
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == ';' || c == ',')
    {
        return Err(err(
            "entry must not contain control characters, whitespace, `;`, or `,`",
        ));
    }
    if entry == "'self'" {
        return Ok(());
    }
    if entry.starts_with('\'') || entry.ends_with('\'') || entry.contains('\'') {
        return Err(err(
            "quoted CSP keywords other than `'self'` are not allowed",
        ));
    }
    if let Some((scheme, rest)) = entry.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("wss") {
            return Err(err("only `https://` and `wss://` origins are permitted"));
        }
        if rest.is_empty() || rest.contains('?') || rest.contains('#') {
            return Err(err(
                "origin must specify a host and must not carry a query or fragment",
            ));
        }
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (rest, None),
        };
        if !is_valid_csp_host_port(authority, false) {
            return Err(err("origin host or port is invalid"));
        }
        if let Some(path) = path
            && (path.contains('*') || path.contains('\\'))
        {
            return Err(err("origin path must not contain `*` or `\\`"));
        }
        return Ok(());
    }
    if entry.contains('/') || entry.contains('?') || entry.contains('#') {
        return Err(err(
            "host pattern must not contain a path, query, or fragment",
        ));
    }
    if !is_valid_csp_host_port(entry, true) {
        return Err(err(
            "entry must be an `https:`/`wss:` origin or host[:port] pattern (optional leading `*.`)",
        ));
    }
    Ok(())
}

pub(crate) fn validate_csp(csp: &UiCsp) -> Result<(), AppsError> {
    for (field, entries) in [
        ("connectDomains", csp.connect_domains.as_slice()),
        ("resourceDomains", csp.resource_domains.as_slice()),
        ("frameDomains", csp.frame_domains.as_slice()),
        ("baseUriDomains", csp.base_uri_domains.as_slice()),
    ] {
        for entry in entries {
            validate_csp_entry(field, entry)?;
        }
    }
    Ok(())
}

#[cfg(any(feature = "server", feature = "client"))]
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

#[cfg(any(feature = "server", feature = "client"))]
const HTML5_DOCTYPE: &str = "<!doctype html";

#[cfg(any(feature = "server", feature = "client"))]
pub(crate) fn validate_html(bytes: &[u8]) -> Result<(), AppsError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(AppsError::EmptyHtml);
    }
    let html = std::str::from_utf8(bytes)
        .map_err(|error| AppsError::InvalidHtml(format!("document is not UTF-8: {error}")))?;
    if let Some(character) = html.chars().find(|&character| {
        character == '\0'
            || (character.is_control() && !matches!(character, '\t' | '\n' | '\r' | '\u{000C}'))
    }) {
        return Err(AppsError::InvalidHtml(format!(
            "document contains disallowed control character U+{:04X}",
            character as u32
        )));
    }

    let document = html.strip_prefix('\u{feff}').unwrap_or(html).trim_start();
    if document.is_empty() {
        return Err(AppsError::EmptyHtml);
    }
    let Some(after_doctype) = document
        .get(..HTML5_DOCTYPE.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(HTML5_DOCTYPE))
        .and_then(|_| document.get(HTML5_DOCTYPE.len()..))
    else {
        return Err(AppsError::InvalidHtml(
            "document must start with an HTML5 `<!doctype html>` declaration".to_owned(),
        ));
    };
    if !after_doctype.starts_with('>')
        && !after_doctype
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
    {
        return Err(AppsError::InvalidHtml(
            "malformed HTML5 doctype declaration".to_owned(),
        ));
    }
    let Some(close_idx) = after_doctype.find('>') else {
        return Err(AppsError::InvalidHtml(
            "unterminated HTML5 doctype declaration".to_owned(),
        ));
    };
    if after_doctype[..close_idx].contains('<') {
        return Err(AppsError::InvalidHtml(
            "malformed HTML5 doctype declaration".to_owned(),
        ));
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
