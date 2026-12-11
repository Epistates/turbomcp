//! Client helpers for MCP Apps capability declaration and metadata reads.

use serde_json::{Value, json};
use turbomcp_client::{Client, ClientBuilder};
use turbomcp_protocol::neutral;

use crate::wire::{
    EXTENSION_ID, LEGACY_RESOURCE_URI_META_KEY, MIME_TYPE, UiResourceMeta, UiToolMeta,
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
        return serde_json::from_value(value.clone()).map(Some);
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
        .cloned()
        .map(serde_json::from_value)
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
        .cloned()
        .map(serde_json::from_value)
        .transpose()
}

/// The tool visibility enum re-exported for matching parsed metadata.
pub use crate::wire::ToolVisibility as Visibility;
