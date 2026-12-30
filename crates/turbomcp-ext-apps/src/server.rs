//! Server half of MCP Apps: capability-gated metadata and `ui://` reads.

use async_trait::async_trait;
use base64::Engine;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use turbomcp_core::{McpError, ProtocolVersion, RequestContext};
use turbomcp_protocol::neutral;
use turbomcp_server::Extension;

use crate::AppsError;
use crate::wire::{
    self, EXTENSION_ID, LEGACY_RESOURCE_URI_META_KEY, MIME_TYPE, UiResourceMeta, UiToolMeta,
};

/// The HTML payload of a UI resource, as text or base64-encoded bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiResourceContent {
    /// A complete HTML5 document.
    Html(String),
    /// Base64-encoded HTML5 document bytes.
    Blob(String),
}

const HTML5_DOCTYPE: &str = "<!doctype html";

fn validate_html(bytes: &[u8]) -> Result<(), AppsError> {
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

/// A predeclared MCP Apps UI resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiResource {
    /// Unique `ui://` URI.
    pub uri: String,
    /// Human-facing display name.
    pub name: String,
    /// What the UI is for.
    pub description: Option<String>,
    /// Host sandbox/rendering preferences.
    pub meta: UiResourceMeta,
    /// The HTML document.
    pub content: UiResourceContent,
}

impl UiResource {
    /// An HTML UI resource served as text.
    ///
    /// # Errors
    /// [`AppsError::InvalidResourceUri`] for a non-`ui://` URI, or
    /// [`AppsError::EmptyHtml`] / [`AppsError::InvalidHtml`] for an empty or
    /// malformed HTML5 document.
    pub fn html(
        uri: impl Into<String>,
        name: impl Into<String>,
        html: impl Into<String>,
    ) -> Result<Self, AppsError> {
        let uri = uri.into();
        wire::validate_ui_uri(&uri)?;
        let html = html.into();
        validate_html(html.as_bytes())?;
        Ok(Self {
            uri,
            name: name.into(),
            description: None,
            meta: UiResourceMeta::new(),
            content: UiResourceContent::Html(html),
        })
    }

    /// An HTML UI resource served as a base64 blob.
    ///
    /// # Errors
    /// [`AppsError::InvalidResourceUri`] for a non-`ui://` URI,
    /// [`AppsError::InvalidBase64`] when `blob` is not valid base64, or
    /// [`AppsError::EmptyHtml`] / [`AppsError::InvalidHtml`] for an empty or
    /// malformed HTML5 document.
    pub fn blob(
        uri: impl Into<String>,
        name: impl Into<String>,
        blob: impl Into<String>,
    ) -> Result<Self, AppsError> {
        let uri = uri.into();
        wire::validate_ui_uri(&uri)?;
        let blob = blob.into();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&blob)
            .map_err(AppsError::InvalidBase64)?;
        validate_html(&decoded)?;
        Ok(Self {
            uri,
            name: name.into(),
            description: None,
            meta: UiResourceMeta::new(),
            content: UiResourceContent::Blob(blob),
        })
    }

    /// Encode HTML bytes into a base64 UI resource.
    ///
    /// # Errors
    /// [`AppsError::InvalidResourceUri`] for a non-`ui://` URI, or
    /// [`AppsError::EmptyHtml`] / [`AppsError::InvalidHtml`] for an empty or
    /// malformed HTML5 document.
    pub fn blob_bytes(
        uri: impl Into<String>,
        name: impl Into<String>,
        html: impl AsRef<[u8]>,
    ) -> Result<Self, AppsError> {
        let bytes = html.as_ref();
        Self::blob(
            uri,
            name,
            base64::engine::general_purpose::STANDARD.encode(bytes),
        )
    }

    /// Set the resource description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set host sandbox/rendering preferences.
    #[must_use]
    pub fn with_meta(mut self, meta: UiResourceMeta) -> Self {
        self.meta = meta;
        self
    }

    /// Set the requested CSP.
    #[must_use]
    pub fn with_csp(mut self, csp: crate::UiCsp) -> Self {
        self.meta.csp = Some(csp);
        self
    }

    /// Set the requested browser permissions.
    #[must_use]
    pub fn with_permissions(mut self, permissions: crate::UiPermissions) -> Self {
        self.meta.permissions = Some(permissions);
        self
    }

    /// Set the visible-boundary preference.
    #[must_use]
    pub fn with_prefers_border(mut self, prefers_border: bool) -> Self {
        self.meta.prefers_border = Some(prefers_border);
        self
    }

    /// Revalidate the URI and content.
    ///
    /// Constructors validate automatically; this is useful after mutating the
    /// public fields directly.
    ///
    /// # Errors
    /// [`AppsError::InvalidResourceUri`] for a non-`ui://` URI,
    /// [`AppsError::InvalidBase64`] for malformed blob content, or
    /// [`AppsError::EmptyHtml`] / [`AppsError::InvalidHtml`] when the decoded
    /// document is empty or is not a valid HTML5 document envelope.
    pub fn validate(&self) -> Result<(), AppsError> {
        wire::validate_ui_uri(&self.uri)?;
        if let Some(csp) = &self.meta.csp {
            wire::validate_csp(csp)?;
        }
        if let Some(domain) = &self.meta.domain {
            wire::validate_domain(domain)?;
        }
        match &self.content {
            UiResourceContent::Html(html) => validate_html(html.as_bytes()),
            UiResourceContent::Blob(blob) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(blob)
                    .map_err(AppsError::InvalidBase64)?;
                validate_html(&decoded)
            }
        }
    }

    fn descriptor(&self) -> neutral::Resource {
        let mut resource =
            neutral::Resource::new(self.uri.clone(), self.name.clone()).with_mime_type(MIME_TYPE);
        resource.description = self.description.clone();
        if !self.meta.is_empty()
            && let Ok(value) = serde_json::to_value(&self.meta)
        {
            resource.meta.insert("ui".to_owned(), value);
        }
        resource
    }

    fn read_contents(&self) -> neutral::ResourceContents {
        let contents = match &self.content {
            UiResourceContent::Html(html) => neutral::ResourceContents::text(&self.uri, html),
            UiResourceContent::Blob(blob) => neutral::ResourceContents::blob(&self.uri, blob),
        }
        .with_mime_type(MIME_TYPE);
        if self.meta.is_empty() {
            contents
        } else if let Ok(value) = serde_json::to_value(&self.meta) {
            contents.with_meta_entry("ui", value)
        } else {
            contents
        }
    }
}

/// MCP Apps (`io.modelcontextprotocol/ui`) server extension.
///
/// It owns no JSON-RPC methods. It shapes `tools/list` and
/// `resources/list`, and serves predeclared `ui://` resources through
/// `resources/read`, for clients that declared the Apps MIME type.
#[derive(Clone)]
pub struct AppsExtension {
    resources: BTreeMap<String, UiResource>,
    tool_meta: BTreeMap<String, UiToolMeta>,
    hide_ui_resources: bool,
    strip_ui_for_unsupported: bool,
    emit_legacy_resource_uri: bool,
}

impl core::fmt::Debug for AppsExtension {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AppsExtension")
            .field("resources", &self.resources.len())
            .field("tool_meta", &self.tool_meta.len())
            .field("hide_ui_resources", &self.hide_ui_resources)
            .field("strip_ui_for_unsupported", &self.strip_ui_for_unsupported)
            .field("emit_legacy_resource_uri", &self.emit_legacy_resource_uri)
            .finish()
    }
}

impl Default for AppsExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl AppsExtension {
    /// An Apps extension with no registered resources or tool metadata.
    #[must_use]
    pub fn new() -> Self {
        Self {
            resources: BTreeMap::new(),
            tool_meta: BTreeMap::new(),
            hide_ui_resources: false,
            strip_ui_for_unsupported: false,
            emit_legacy_resource_uri: false,
        }
    }

    /// Register a UI resource. Replaces one with the same URI.
    ///
    /// # Panics
    /// If `resource` was assembled through its public fields and fails
    /// [`UiResource::validate`]. Use
    /// [`try_with_resource`](Self::try_with_resource) to handle that case
    /// without a panic.
    #[must_use]
    pub fn with_resource(self, resource: UiResource) -> Self {
        let uri = resource.uri.clone();
        self.try_with_resource(resource)
            .unwrap_or_else(|error| panic!("invalid MCP Apps resource `{uri}`: {error}"))
    }

    /// Register a validated UI resource. Replaces one with the same URI.
    ///
    /// # Errors
    /// Returns the error from [`UiResource::validate`] without registering the
    /// resource.
    pub fn try_with_resource(mut self, resource: UiResource) -> Result<Self, AppsError> {
        resource.validate()?;
        self.resources.insert(resource.uri.clone(), resource);
        Ok(self)
    }

    /// Register every UI resource in `resources`.
    ///
    /// # Panics
    /// If any resource fails [`UiResource::validate`].
    #[must_use]
    pub fn with_resources(self, resources: impl IntoIterator<Item = UiResource>) -> Self {
        let mut extension = self;
        for resource in resources {
            extension = extension.with_resource(resource);
        }
        extension
    }

    /// Register every validated UI resource in `resources`.
    ///
    /// # Errors
    /// Returns the first [`UiResource::validate`] failure. This method consumes
    /// `self`, so no partially updated extension is returned on failure.
    pub fn try_with_resources(
        self,
        resources: impl IntoIterator<Item = UiResource>,
    ) -> Result<Self, AppsError> {
        let mut extension = self;
        for resource in resources {
            extension = extension.try_with_resource(resource)?;
        }
        Ok(extension)
    }

    /// Attach `_meta.ui` to `tool_name` in `tools/list`.
    #[must_use]
    pub fn with_tool_meta(mut self, tool_name: impl Into<String>, meta: UiToolMeta) -> Self {
        self.tool_meta.insert(tool_name.into(), meta);
        self
    }

    /// Omit `ui://` resources from listings while retaining direct reads.
    #[must_use]
    pub fn hide_ui_resources(mut self, hide: bool) -> Self {
        self.hide_ui_resources = hide;
        self
    }

    /// Strip `_meta.ui` from UI-linked tools sent to clients without Apps
    /// support. App-only tools are always omitted for those clients.
    #[must_use]
    pub fn strip_ui_for_unsupported(mut self, strip: bool) -> Self {
        self.strip_ui_for_unsupported = strip;
        self
    }

    /// Also emit the deprecated flat `_meta["ui/resourceUri"]` key for hosts
    /// that have not migrated to `_meta.ui.resourceUri`. Default off.
    #[must_use]
    pub fn emit_legacy_resource_uri(mut self, emit: bool) -> Self {
        self.emit_legacy_resource_uri = emit;
        self
    }

    /// Whether this caller declared the Apps extension with the required
    /// HTML MIME type.
    #[must_use]
    pub fn supports(context: &RequestContext) -> bool {
        supports_apps(context)
    }
}

fn supports_apps(context: &RequestContext) -> bool {
    context
        .client_capabilities
        .as_ref()
        .and_then(|capabilities| capabilities.get("extensions"))
        .and_then(Value::as_object)
        .and_then(|extensions| extensions.get(EXTENSION_ID))
        .and_then(Value::as_object)
        .and_then(|settings| settings.get("mimeTypes"))
        .and_then(Value::as_array)
        .is_some_and(|mime_types| {
            mime_types
                .iter()
                .any(|mime_type| mime_type.as_str() == Some(MIME_TYPE))
        })
}

enum ToolVisibilityCheck {
    AllowModel,
    HideFromModel,
}

fn check_model_visibility(
    tool: &neutral::Tool,
    override_meta: Option<&UiToolMeta>,
) -> ToolVisibilityCheck {
    if let Some(meta) = override_meta {
        return if meta.allows_model() {
            ToolVisibilityCheck::AllowModel
        } else {
            ToolVisibilityCheck::HideFromModel
        };
    }
    let Some(value) = tool.meta.get("ui") else {
        return ToolVisibilityCheck::AllowModel;
    };
    match serde::Deserialize::deserialize(value) {
        Ok::<UiToolMeta, _>(meta) => {
            if meta.allows_model() {
                ToolVisibilityCheck::AllowModel
            } else {
                ToolVisibilityCheck::HideFromModel
            }
        }
        Err(_) => {
            // Fail closed when `_meta.ui` carries an explicit but malformed
            // `visibility` field so an app-only tool cannot leak to a client
            // without Apps support.
            if value.get("visibility").is_some() {
                ToolVisibilityCheck::HideFromModel
            } else {
                ToolVisibilityCheck::AllowModel
            }
        }
    }
}

fn stamp_tool(tool: &mut neutral::Tool, meta: &UiToolMeta, legacy_flat: bool) {
    if let Ok(value) = serde_json::to_value(meta) {
        tool.meta.insert("ui".to_owned(), value);
    }
    if legacy_flat && let Some(uri) = &meta.resource_uri {
        tool.meta.insert(
            LEGACY_RESOURCE_URI_META_KEY.to_owned(),
            Value::String(uri.clone()),
        );
    }
}

#[async_trait]
impl Extension for AppsExtension {
    fn id(&self) -> &'static str {
        EXTENSION_ID
    }

    fn settings(&self) -> Value {
        Value::Object(Map::new())
    }

    fn protocol_versions(&self) -> &'static [ProtocolVersion] {
        &[
            ProtocolVersion::V2025_06_18,
            ProtocolVersion::V2025_11_25,
            ProtocolVersion::V2026_07_28,
        ]
    }

    fn contributes_resources(&self) -> bool {
        !self.resources.is_empty()
    }

    fn caller_specific_lists(&self) -> bool {
        true
    }

    async fn transform_tools(
        &self,
        tools: &mut Vec<neutral::Tool>,
        _params: &neutral::ListParams,
        context: &RequestContext,
    ) -> Result<(), McpError> {
        let supported = supports_apps(context);
        if supported {
            for tool in tools.iter_mut() {
                if let Some(meta) = self.tool_meta.get(&tool.name) {
                    stamp_tool(tool, meta, self.emit_legacy_resource_uri);
                }
            }
            return Ok(());
        }

        tools.retain(|tool| {
            matches!(
                check_model_visibility(tool, self.tool_meta.get(&tool.name)),
                ToolVisibilityCheck::AllowModel
            )
        });
        if self.strip_ui_for_unsupported {
            for tool in tools {
                tool.meta.remove("ui");
                tool.meta.remove(LEGACY_RESOURCE_URI_META_KEY);
            }
        } else {
            for tool in tools {
                if let Some(meta) = self.tool_meta.get(&tool.name) {
                    stamp_tool(tool, meta, false);
                }
            }
        }
        Ok(())
    }

    async fn transform_resources(
        &self,
        resources: &mut Vec<neutral::Resource>,
        _params: &neutral::ListParams,
        context: &RequestContext,
    ) -> Result<(), McpError> {
        let supported = supports_apps(context);
        if !supported || self.hide_ui_resources {
            resources.retain(|resource| !wire::is_ui_scheme(&resource.uri));
            return Ok(());
        }
        if self.resources.is_empty() {
            return Ok(());
        }

        let mut present = BTreeSet::new();
        for resource in resources.iter_mut() {
            if let Some(registered) = self.resources.get(&resource.uri) {
                present.insert(resource.uri.clone());
                if !registered.meta.is_empty()
                    && let Ok(value) = serde_json::to_value(&registered.meta)
                {
                    resource.meta.insert("ui".to_owned(), value);
                }
                resource.mime_type = Some(MIME_TYPE.to_owned());
            }
        }
        for (uri, resource) in &self.resources {
            if !present.contains(uri) {
                resources.push(resource.descriptor());
            }
        }
        Ok(())
    }

    async fn transform_resource_templates(
        &self,
        templates: &mut Vec<neutral::ResourceTemplate>,
        _params: &neutral::ListParams,
        context: &RequestContext,
    ) -> Result<(), McpError> {
        if !supports_apps(context) || self.hide_ui_resources {
            templates.retain(|template| !wire::is_ui_scheme(&template.uri_template));
        }
        Ok(())
    }

    async fn read_resource(
        &self,
        uri: &str,
        context: &RequestContext,
    ) -> Option<Result<neutral::ReadResourceResult, McpError>> {
        if !supports_apps(context) {
            return wire::is_ui_scheme(uri).then(|| {
                Err(McpError::invalid_params(format!(
                    "client did not declare {EXTENSION_ID} with {MIME_TYPE}"
                )))
            });
        }
        if let Some(resource) = self.resources.get(uri) {
            return Some(Ok(neutral::ReadResourceResult::new(vec![
                resource.read_contents(),
            ])));
        }
        wire::is_ui_scheme(uri).then(|| {
            Err(McpError::invalid_params(format!(
                "no MCP Apps resource is served at {uri}"
            )))
        })
    }
}

/// Build an empty extension settings value for a client declaration.
#[must_use]
pub fn settings() -> Value {
    json!({})
}
