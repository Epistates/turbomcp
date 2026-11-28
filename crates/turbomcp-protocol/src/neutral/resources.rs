use super::*;

// ---- resources ----------------------------------------------------------------

/// A resource descriptor (`resources/list`).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Resource {
    /// The resource URI (what `resources/read` references).
    pub uri: String,
    /// Programmatic identifier / fallback display name.
    pub name: String,
    /// Optional human-facing display name.
    pub title: Option<String>,
    /// Optional natural-language description (a hint to the model).
    pub description: Option<String>,
    /// MIME type, if known.
    pub mime_type: Option<String>,
    /// Raw content size in bytes (before any encoding), if known.
    pub size: Option<u64>,
    /// Display/consumption annotations (audience, priority, last-modified).
    pub annotations: Option<Annotations>,
    /// Sized icons a client can display for this resource.
    pub icons: Vec<Icon>,
    /// Arbitrary namespaced `_meta` (empty = absent on the wire).
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl Resource {
    /// A resource with the given URI and name.
    pub fn new(uri: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            extra: Map::new(),
            uri: uri.into(),
            name: name.into(),
            title: None,
            description: None,
            mime_type: None,
            size: None,
            annotations: None,
            icons: Vec::new(),
            meta: Map::new(),
        }
    }

    /// Set the title (builder style).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the description (builder style).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the MIME type (builder style).
    #[must_use]
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }

    /// Set the raw content size in bytes (builder style).
    #[must_use]
    pub fn with_size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    /// Set the display/consumption annotations (builder style).
    #[must_use]
    pub fn with_annotations(mut self, annotations: Annotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Add a display icon (builder style).
    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.icons.push(icon);
        self
    }

    /// Set a namespaced `_meta` entry (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }
}

/// Display/consumption annotations on resources and resource templates (the
/// spec's `Annotations`): who the item is for, how important it is, and when
/// it last changed. All advisory.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Annotations {
    /// Intended audience(s); empty = unspecified.
    pub audience: Vec<Role>,
    /// Importance, `0.0` (least) ..= `1.0` (most important).
    pub priority: Option<f64>,
    /// ISO 8601 timestamp of the last modification.
    pub last_modified: Option<String>,
}

impl Annotations {
    /// Annotations with every field unset.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an intended audience role.
    #[must_use]
    pub fn with_audience(mut self, role: Role) -> Self {
        self.audience.push(role);
        self
    }

    /// Set the priority (`0.0` ..= `1.0`).
    #[must_use]
    pub fn with_priority(mut self, priority: f64) -> Self {
        self.priority = Some(priority);
        self
    }

    /// Set the last-modified timestamp (ISO 8601).
    #[must_use]
    pub fn with_last_modified(mut self, when: impl Into<String>) -> Self {
        self.last_modified = Some(when.into());
        self
    }
}

/// The contents of a read resource (`resources/read`): UTF-8 text or a
/// base64-encoded binary blob. `#[non_exhaustive]` (enum and variants) so
/// future kinds and per-variant spec fields slot in — construct via
/// [`ResourceContents::text`]/[`blob`](ResourceContents::blob) and match with
/// `..`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ResourceContents {
    /// Text contents.
    #[non_exhaustive]
    Text {
        /// URI these contents belong to.
        uri: String,
        /// MIME type, if known.
        mime_type: Option<String>,
        /// The text.
        text: String,
        /// Arbitrary `_meta` for these contents (namespaced keys per the
        /// spec's `_meta` conventions — e.g. the Apps extension's `_meta.ui`).
        /// Empty = absent on the wire.
        meta: Map<String, Value>,
    },
    /// Binary contents, base64-encoded.
    #[non_exhaustive]
    Blob {
        /// URI these contents belong to.
        uri: String,
        /// MIME type, if known.
        mime_type: Option<String>,
        /// Base64-encoded bytes.
        blob: String,
        /// Arbitrary `_meta` for these contents. Empty = absent on the wire.
        meta: Map<String, Value>,
    },
}

impl ResourceContents {
    /// Text contents for `uri` (no MIME type).
    pub fn text(uri: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Text {
            uri: uri.into(),
            mime_type: None,
            text: text.into(),
            meta: Map::new(),
        }
    }

    /// Base64 binary contents for `uri` (no MIME type).
    pub fn blob(uri: impl Into<String>, blob: impl Into<String>) -> Self {
        Self::Blob {
            uri: uri.into(),
            mime_type: None,
            blob: blob.into(),
            meta: Map::new(),
        }
    }

    /// Set the MIME type on either variant (builder style).
    #[must_use]
    pub fn with_mime_type(mut self, mime: impl Into<String>) -> Self {
        match &mut self {
            Self::Text { mime_type, .. } | Self::Blob { mime_type, .. } => {
                *mime_type = Some(mime.into());
            }
        }
        self
    }

    /// Add one `_meta` entry to either variant (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        match &mut self {
            Self::Text { meta, .. } | Self::Blob { meta, .. } => {
                meta.insert(key.into(), value);
            }
        }
        self
    }

    /// These contents as an embedded resource carries them. Embedded
    /// resources "MUST include … the appropriate MIME type" (prompts.mdx), but
    /// `resources/read` contents may omit it, so contents without one are
    /// labelled `text/plain` or `application/octet-stream`.
    pub(super) fn embedded(mut self) -> Self {
        match &mut self {
            Self::Text { mime_type, .. } => {
                mime_type.get_or_insert_with(|| "text/plain".into());
            }
            Self::Blob { mime_type, .. } => {
                mime_type.get_or_insert_with(|| "application/octet-stream".into());
            }
        }
        self
    }
}

/// Result of `resources/list`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ListResourcesResult {
    /// The resources offered.
    pub resources: Vec<Resource>,
    /// Opaque pagination cursor; `Some` means more pages follow.
    pub next_cursor: Option<String>,
    /// Cache policy (SEP-2549); `None` = the server's configured default.
    pub cache: Option<CachePolicy>,
    /// The result's `_meta` (empty = absent on the wire). Keys under
    /// `io.modelcontextprotocol/` belong to the protocol and the framework
    /// sets them, so a handler's are not sent.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl ListResourcesResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A single-page result over `resources`.
    pub fn new(resources: Vec<Resource>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            resources,
            next_cursor: None,
            cache: None,
        }
    }

    /// Set this result's cache policy (wins over the server default).
    #[must_use]
    pub fn with_cache(mut self, cache: CachePolicy) -> Self {
        self.cache = Some(cache);
        self
    }
}

impl Cacheable for ListResourcesResult {
    fn cache_policy_mut(&mut self) -> &mut Option<CachePolicy> {
        &mut self.cache
    }
}

/// Result of `resources/read`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ReadResourceResult {
    /// One or more content items (a single resource may expand to several).
    pub contents: Vec<ResourceContents>,
    /// Cache policy (SEP-2549); `None` = the server's configured default.
    pub cache: Option<CachePolicy>,
    /// The result's `_meta` (empty = absent on the wire). Keys under
    /// `io.modelcontextprotocol/` belong to the protocol and the framework
    /// sets them, so a handler's are not sent.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl ReadResourceResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A result carrying the given contents.
    pub fn new(contents: Vec<ResourceContents>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            contents,
            cache: None,
        }
    }

    /// Fill in `mime_type` on any contents that did not set one.
    ///
    /// `#[resource(mime_type = "…")]` reached `resources/list` but never the
    /// read, so a client that consulted the catalogue and then read the
    /// resource got two different answers: the declared type and nothing.
    /// A handler that set its own wins — the declaration is the default, not
    /// an override.
    #[must_use]
    pub fn with_default_mime_type(mut self, mime_type: &str) -> Self {
        for contents in &mut self.contents {
            let slot = match contents {
                ResourceContents::Text { mime_type, .. }
                | ResourceContents::Blob { mime_type, .. } => mime_type,
            };
            if slot.is_none() {
                *slot = Some(mime_type.into());
            }
        }
        self
    }

    /// A result carrying a single text item.
    pub fn text(uri: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            contents: alloc::vec![ResourceContents::text(uri, text)],
            cache: None,
        }
    }

    /// Set this result's cache policy (wins over the server default).
    #[must_use]
    pub fn with_cache(mut self, cache: CachePolicy) -> Self {
        self.cache = Some(cache);
        self
    }
}

impl Cacheable for ReadResourceResult {
    fn cache_policy_mut(&mut self) -> &mut Option<CachePolicy> {
        &mut self.cache
    }
}

/// A resource template (`resources/templates/list`): a URI Template (RFC 6570)
/// describing a family of resources.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ResourceTemplate {
    /// URI Template (e.g. `file://{path}`).
    pub uri_template: String,
    /// Programmatic identifier / fallback display name.
    pub name: String,
    /// Optional human-facing display name.
    pub title: Option<String>,
    /// Optional natural-language description.
    pub description: Option<String>,
    /// MIME type shared by all matching resources, if uniform.
    pub mime_type: Option<String>,
    /// Display/consumption annotations (audience, priority, last-modified).
    pub annotations: Option<Annotations>,
    /// Sized icons a client can display for matching resources.
    pub icons: Vec<Icon>,
    /// Arbitrary namespaced `_meta` (empty = absent on the wire).
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl ResourceTemplate {
    /// A template with the given URI Template and name.
    pub fn new(uri_template: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            extra: Map::new(),
            uri_template: uri_template.into(),
            name: name.into(),
            title: None,
            description: None,
            mime_type: None,
            annotations: None,
            icons: Vec::new(),
            meta: Map::new(),
        }
    }

    /// Set the display/consumption annotations (builder style).
    #[must_use]
    pub fn with_annotations(mut self, annotations: Annotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Add a display icon (builder style).
    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.icons.push(icon);
        self
    }

    /// Set a namespaced `_meta` entry (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// Set the description (builder style).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the title (builder style).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the MIME type (builder style).
    #[must_use]
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }
}

/// Result of `resources/templates/list`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ListResourceTemplatesResult {
    /// The templates offered.
    pub resource_templates: Vec<ResourceTemplate>,
    /// Opaque pagination cursor; `Some` means more pages follow.
    pub next_cursor: Option<String>,
    /// Cache policy (SEP-2549); `None` = the server's configured default.
    pub cache: Option<CachePolicy>,
    /// The result's `_meta` (empty = absent on the wire). Keys under
    /// `io.modelcontextprotocol/` belong to the protocol and the framework
    /// sets them, so a handler's are not sent.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl ListResourceTemplatesResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A single-page result over `resource_templates`.
    pub fn new(resource_templates: Vec<ResourceTemplate>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            resource_templates,
            next_cursor: None,
            cache: None,
        }
    }

    /// Set this result's cache policy (wins over the server default).
    #[must_use]
    pub fn with_cache(mut self, cache: CachePolicy) -> Self {
        self.cache = Some(cache);
        self
    }
}

impl Cacheable for ListResourceTemplatesResult {
    fn cache_policy_mut(&mut self) -> &mut Option<CachePolicy> {
        &mut self.cache
    }
}

/// `resources/read` parameters (the framework strips wire `_meta` into
/// `RequestContext` before the handler sees this).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReadResourceParams {
    /// URI of the resource to read.
    pub uri: String,
}

impl ReadResourceParams {
    /// Construct from a URI.
    pub fn new(uri: impl Into<String>) -> Self {
        Self { uri: uri.into() }
    }
}
