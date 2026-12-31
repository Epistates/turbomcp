//! Client helpers for MCP Apps capability declaration and metadata reads.

use base64::Engine as _;
use serde_json::{Value, json};
use turbomcp_client::{Client, ClientBuilder, ClientError};
use turbomcp_protocol::neutral;

use crate::AppsError;
use crate::wire::{
    self, EXTENSION_ID, LEGACY_RESOURCE_URI_META_KEY, MIME_TYPE, UiResourceMeta, UiToolMeta,
};

/// Declare MCP Apps support with the required HTML MIME type.
#[must_use]
pub fn declare(builder: ClientBuilder) -> ClientBuilder {
    builder.with_extension(EXTENSION_ID, json!({ "mimeTypes": [MIME_TYPE] }))
}

/// Declare Apps support with additional MIME types (future formats).
///
/// The required `text/html;profile=mcp-app` value is always included.
#[must_use]
pub fn declare_with_mime_types(
    builder: ClientBuilder,
    mime_types: impl IntoIterator<Item = impl Into<String>>,
) -> ClientBuilder {
    let mut all = vec![MIME_TYPE.to_owned()];
    for mime_type in mime_types {
        let mime_type = mime_type.into();
        if !all.contains(&mime_type) {
            all.push(mime_type);
        }
    }
    builder.with_extension(EXTENSION_ID, json!({ "mimeTypes": all }))
}

/// Whether the connected server advertised `io.modelcontextprotocol/ui`.
#[must_use]
pub fn server_supports_apps(client: &Client) -> bool {
    client
        .server_capabilities()
        .extensions
        .contains_key(EXTENSION_ID)
}

/// Read `_meta.ui` from a tool, including the deprecated flat
/// `ui/resourceUri` fallback.
///
/// `Ok(None)` means the tool has no Apps metadata.
///
/// # Errors
/// Returns a deserialization error when `_meta.ui` is not valid Apps tool
/// metadata.
pub fn tool_meta(tool: &neutral::Tool) -> Result<Option<UiToolMeta>, serde_json::Error> {
    if let Some(value) = tool.meta.get("ui") {
        return serde::Deserialize::deserialize(value).map(Some);
    }
    Ok(tool
        .meta
        .get(LEGACY_RESOURCE_URI_META_KEY)
        .and_then(Value::as_str)
        .map(|uri| UiToolMeta {
            resource_uri: Some(uri.to_owned()),
            visibility: None,
        }))
}

/// Read `_meta.ui` from a resource descriptor.
///
/// `Ok(None)` means the resource has no Apps metadata.
///
/// # Errors
/// Returns a deserialization error when `_meta.ui` is not valid Apps resource
/// metadata.
pub fn resource_meta(
    resource: &neutral::Resource,
) -> Result<Option<UiResourceMeta>, serde_json::Error> {
    resource
        .meta
        .get("ui")
        .map(serde::Deserialize::deserialize)
        .transpose()
}

/// Read `_meta.ui` from `resources/read` contents.
///
/// `Ok(None)` means the contents carry no Apps metadata.
///
/// # Errors
/// Returns a deserialization error when `_meta.ui` is not valid Apps resource
/// metadata.
pub fn resource_meta_from_contents(
    contents: &neutral::ResourceContents,
) -> Result<Option<UiResourceMeta>, serde_json::Error> {
    let meta = match contents {
        neutral::ResourceContents::Text { meta, .. }
        | neutral::ResourceContents::Blob { meta, .. } => meta,
        _ => return Ok(None),
    };
    meta.get("ui")
        .map(serde::Deserialize::deserialize)
        .transpose()
}

/// A UI resource fetched via `resources/read` and validated against the MCP
/// Apps MIME type, HTML5 envelope, and metadata rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiResourceDocument {
    /// The resource URI.
    pub uri: String,
    /// Validated UTF-8 HTML5 document.
    pub html: String,
    /// Validated `_meta.ui` resource metadata, when present.
    pub meta: Option<UiResourceMeta>,
}

/// Why [`read_ui_resource`] could not read or validate a UI resource.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReadUiResourceError {
    /// The underlying MCP client request failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The URI, MIME type, HTML envelope, CSP, or domain failed validation.
    #[error(transparent)]
    Apps(#[from] AppsError),
    /// The server returned an empty `contents` array.
    #[error("resources/read for `{0}` returned no contents")]
    EmptyContents(String),
    /// `_meta.ui` on the resource contents could not be deserialized.
    #[error("invalid `_meta.ui` on UI resource: {0}")]
    InvalidMeta(#[from] serde_json::Error),
}

/// Read a `ui://` resource through `resources/read` and validate its MIME
/// type (`text/html;profile=mcp-app`), HTML5 document envelope, and `_meta.ui`
/// CSP/domain metadata.
///
/// # Errors
/// Returns [`ReadUiResourceError`] if the URI is invalid, the server did not
/// advertise `io.modelcontextprotocol/ui`, the request fails, or the returned
/// contents fail MCP Apps validation.
pub async fn read_ui_resource(
    client: &Client,
    uri: &str,
) -> Result<UiResourceDocument, ReadUiResourceError> {
    wire::validate_ui_uri(uri)?;
    if !server_supports_apps(client) {
        return Err(ReadUiResourceError::Client(
            ClientError::CapabilityMissing {
                capability: format!("extensions.{EXTENSION_ID}"),
                method: "resources/read".to_owned(),
            },
        ));
    }
    let result = client.read_resource(uri.to_owned()).await?;
    let contents = result
        .contents
        .first()
        .ok_or_else(|| ReadUiResourceError::EmptyContents(uri.to_owned()))?;
    parse_ui_resource_contents(uri, contents)
}

pub(crate) fn parse_ui_resource_contents(
    fallback_uri: &str,
    contents: &neutral::ResourceContents,
) -> Result<UiResourceDocument, ReadUiResourceError> {
    let (content_uri, mime_type, bytes) = match contents {
        neutral::ResourceContents::Text {
            uri,
            mime_type,
            text,
            ..
        } => (uri.as_str(), mime_type.as_deref(), text.as_bytes().to_vec()),
        neutral::ResourceContents::Blob {
            uri,
            mime_type,
            blob,
            ..
        } => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(blob)
                .map_err(AppsError::InvalidBase64)?;
            (uri.as_str(), mime_type.as_deref(), decoded)
        }
        _ => {
            return Err(ReadUiResourceError::EmptyContents(fallback_uri.to_owned()));
        }
    };
    if mime_type != Some(MIME_TYPE) {
        return Err(AppsError::InvalidMimeType(mime_type.unwrap_or("<missing>").to_owned()).into());
    }
    wire::validate_html(&bytes)?;
    let html = String::from_utf8(bytes)
        .map_err(|error| AppsError::InvalidHtml(format!("document is not UTF-8: {error}")))?;
    let meta = resource_meta_from_contents(contents)?;
    if let Some(meta) = &meta {
        if let Some(csp) = &meta.csp {
            wire::validate_csp(csp)?;
        }
        if let Some(domain) = &meta.domain {
            wire::validate_domain(domain)?;
        }
    }
    Ok(UiResourceDocument {
        uri: if content_uri.is_empty() {
            fallback_uri.to_owned()
        } else {
            content_uri.to_owned()
        },
        html,
        meta,
    })
}

/// The tool visibility enum re-exported for matching parsed metadata.
pub use crate::wire::ToolVisibility as Visibility;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ui_resource_contents_validates_mime_html_and_meta() {
        let valid = neutral::ResourceContents::text(
            "ui://weather/dashboard",
            "<!doctype html><html><body>ok</body></html>",
        )
        .with_mime_type(MIME_TYPE)
        .with_meta_entry(
            "ui",
            json!({
                "csp": { "connectDomains": ["https://api.example.com"] },
                "prefersBorder": true
            }),
        );
        let doc = parse_ui_resource_contents("ui://weather/dashboard", &valid).unwrap();
        assert_eq!(doc.uri, "ui://weather/dashboard");
        assert!(doc.html.starts_with("<!doctype html>"));
        assert_eq!(doc.meta.unwrap().prefers_border, Some(true));

        let blob = neutral::ResourceContents::blob(
            "ui://weather/blob",
            base64::engine::general_purpose::STANDARD
                .encode(b"<!doctype html><html><body>blob</body></html>"),
        )
        .with_mime_type(MIME_TYPE);
        let doc = parse_ui_resource_contents("ui://weather/blob", &blob).unwrap();
        assert!(doc.html.contains("blob"));

        let wrong_mime = neutral::ResourceContents::text(
            "ui://weather/dashboard",
            "<!doctype html><html></html>",
        )
        .with_mime_type("text/html");
        assert!(matches!(
            parse_ui_resource_contents("ui://weather/dashboard", &wrong_mime),
            Err(ReadUiResourceError::Apps(AppsError::InvalidMimeType(_)))
        ));

        let bad_csp = neutral::ResourceContents::text(
            "ui://weather/dashboard",
            "<!doctype html><html></html>",
        )
        .with_mime_type(MIME_TYPE)
        .with_meta_entry(
            "ui",
            json!({ "csp": { "connectDomains": ["'unsafe-inline'"] } }),
        );
        assert!(matches!(
            parse_ui_resource_contents("ui://weather/dashboard", &bad_csp),
            Err(ReadUiResourceError::Apps(AppsError::InvalidCsp { .. }))
        ));
    }
}
