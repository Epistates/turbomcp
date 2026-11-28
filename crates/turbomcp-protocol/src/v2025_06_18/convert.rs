//! Bridges between the `2025-06-18` and `2025-11-25` wire types.
//!
//! # Why these go through `2025-11-25` rather than straight from `neutral`
//!
//! `2025-06-18` is `2025-11-25` minus a short, closed list of additions:
//! `icons`, `Tool.execution`, `ServerCapabilities.tasks`, and
//! `Implementation.description`/`websiteUrl`. Twenty-odd of the types are
//! field-for-field identical. Writing a second full set of `From<neutral::_>`
//! impls would duplicate that, and — worse — a field added to a neutral type
//! later would compile fine while silently never reaching the `2025-06-18`
//! wire.
//!
//! So the neutral conversion happens **once**, into `2025-11-25`, and each
//! type here is a narrow step down from it. Every conversion destructures its
//! source exhaustively — no `..` patterns — so adding a field to either wire
//! is a *compile error* here until someone decides what the other revision
//! does with it. That is the property the whole arrangement exists for.
//!
//! Both revisions are frozen published specs, so this couples two fixed points.
//! The draft — which still moves — has its own direct conversions from the
//! neutral types and does not participate here.

use alloc::string::String;
use alloc::vec::Vec;

use crate::v2025_06_18::types as v06;
use crate::v2025_11_25::types as v11;

/// `$schema` has no declared home on the `2025-06-18` tool schemas. A
/// `2025-06-18` server may still send one in the open part, so a client lifts
/// it back out; the server never sends one (see the step-down below).
const SCHEMA_KEYWORD: &str = "$schema";

// ---- exhaustive bidirectional conversion macros --------------------------------

/// Bidirectional `From` between identical one-variant tag enums. Exhaustive:
/// adding a variant on either side is a compile error.
macro_rules! same_tag {
    ($($ty:ident :: $variant:ident),* $(,)?) => {$(
        impl From<v11::$ty> for v06::$ty {
            fn from(tag: v11::$ty) -> Self {
                match tag {
                    v11::$ty::$variant => Self::$variant,
                }
            }
        }
        impl From<v06::$ty> for v11::$ty {
            fn from(tag: v06::$ty) -> Self {
                match tag {
                    v06::$ty::$variant => Self::$variant,
                }
            }
        }
    )*};
}

/// Bidirectional `From` between enums with matching unit or single-field tuple
/// variants. Exhaustive match in both directions.
macro_rules! bi_enum {
    ($ty:ident { $($variant:ident),* $(,)? }) => {
        impl From<v11::$ty> for v06::$ty {
            fn from(v: v11::$ty) -> Self {
                match v {
                    $(v11::$ty::$variant => Self::$variant,)*
                }
            }
        }
        impl From<v06::$ty> for v11::$ty {
            fn from(v: v06::$ty) -> Self {
                match v {
                    $(v06::$ty::$variant => Self::$variant,)*
                }
            }
        }
    };
    ($ty:ident { $($variant:ident(into)),* $(,)? }) => {
        impl From<v11::$ty> for v06::$ty {
            fn from(v: v11::$ty) -> Self {
                match v {
                    $(v11::$ty::$variant(x) => Self::$variant(x.into()),)*
                }
            }
        }
        impl From<v06::$ty> for v11::$ty {
            fn from(v: v06::$ty) -> Self {
                match v {
                    $(v06::$ty::$variant(x) => Self::$variant(x.into()),)*
                }
            }
        }
    };
}

/// Field conversion expression used by [`bi_struct!`].
macro_rules! bi_field {
    ($name:ident, pass) => {
        $name
    };
    ($name:ident, into) => {
        $name.into()
    };
    ($name:ident, opt) => {
        $name.map(Into::into)
    };
    ($name:ident, vec) => {
        $name.into_iter().map(Into::into).collect()
    };
    ($name:ident, extra) => {
        crate::neutral::undeclared($name, Self::DECLARED)
    };
}

/// Exhaustive bidirectional `From` between `v11::$ty` and `v06::$ty`.
///
/// Every field is destructured by name with no `..` pattern so adding a field
/// to either generated wire type is a compile error. Optional `v11_only` fields
/// are dropped when stepping down (`v11 -> v06`) and filled with their default
/// when stepping up (`v06 -> v11`).
macro_rules! bi_struct {
    (
        $(#[$meta:meta])*
        $ty:ident {
            $($field:ident : $kind:ident),* $(,)?
        }
        $(v11_only { $($only:ident : $default:expr),* $(,)? })?
    ) => {
        impl From<v11::$ty> for v06::$ty {
            $(#[$meta])*
            fn from(src: v11::$ty) -> Self {
                let v11::$ty {
                    $($field,)*
                    $($($only: _,)*)?
                } = src;
                Self {
                    $($field: bi_field!($field, $kind),)*
                }
            }
        }
        impl From<v06::$ty> for v11::$ty {
            fn from(src: v06::$ty) -> Self {
                let v06::$ty {
                    $($field,)*
                } = src;
                Self {
                    $($field: bi_field!($field, $kind),)*
                    $($($only: $default,)*)?
                }
            }
        }
    };
}

/// Bidirectional `From` for `ToolInputSchema` / `ToolOutputSchema`: drops
/// `$schema` on `2025-06-18` (SEP-1613 defaults to 2020-12 which draft-07
/// validators reject) and lifts it back out of `extra` when stepping up.
macro_rules! bi_tool_schema {
    ($($ty:ident),* $(,)?) => {$(
        impl From<v11::$ty> for v06::$ty {
            fn from(s: v11::$ty) -> Self {
                let v11::$ty {
                    properties,
                    required,
                    schema: _,
                    type_,
                    extra,
                } = s;
                Self {
                    properties: properties.map(Into::into),
                    required,
                    type_,
                    extra,
                }
            }
        }
        impl From<v06::$ty> for v11::$ty {
            fn from(s: v06::$ty) -> Self {
                let v06::$ty {
                    properties,
                    required,
                    type_,
                    mut extra,
                } = s;
                let schema = extra
                    .remove(SCHEMA_KEYWORD)
                    .and_then(|v| v.as_str().map(String::from));
                Self {
                    properties: properties.map(Into::into),
                    required,
                    schema,
                    type_,
                    extra,
                }
            }
        }
    )*};
}

// ---- shared shapes -------------------------------------------------------------

same_tag!(
    TextContentType::Text,
    ImageContentType::Image,
    AudioContentType::Audio,
    ResourceLinkType::ResourceLink,
    EmbeddedResourceType::Resource,
);

impl From<v11::JsonObject> for v06::JsonObject {
    fn from(o: v11::JsonObject) -> Self {
        Self(o.0)
    }
}

impl From<v06::JsonObject> for v11::JsonObject {
    fn from(o: v06::JsonObject) -> Self {
        Self(o.0)
    }
}

// ---- leaves ------------------------------------------------------------------

bi_enum!(Role { Assistant, User });

bi_struct!(Annotations {
    audience: vec,
    last_modified: pass,
    priority: pass,
});

bi_struct!(ToolAnnotations {
    destructive_hint: pass,
    idempotent_hint: pass,
    open_world_hint: pass,
    read_only_hint: pass,
    title: pass,
});

// ---- resource contents ---------------------------------------------------------

bi_struct!(TextResourceContents {
    meta: pass,
    mime_type: pass,
    text: pass,
    uri: pass,
});

bi_struct!(BlobResourceContents {
    blob: pass,
    meta: pass,
    mime_type: pass,
    uri: pass,
});

bi_enum!(ReadResourceResultContentsItem {
    TextResourceContents(into),
    BlobResourceContents(into),
});

bi_enum!(EmbeddedResourceResource {
    TextResourceContents(into),
    BlobResourceContents(into),
});

// ---- content blocks ------------------------------------------------------------

bi_struct!(TextContent {
    annotations: opt,
    meta: pass,
    text: pass,
    type_: into,
});

bi_struct!(ImageContent {
    annotations: opt,
    data: pass,
    meta: pass,
    mime_type: pass,
    type_: into,
});

bi_struct!(AudioContent {
    annotations: opt,
    data: pass,
    meta: pass,
    mime_type: pass,
    type_: into,
});

bi_struct!(
    /// Drops `icons` — `2025-06-18` has no field for them.
    ResourceLink {
        annotations: opt,
        description: pass,
        meta: pass,
        mime_type: pass,
        name: pass,
        size: pass,
        title: pass,
        type_: into,
        uri: pass,
    }
    v11_only { icons: Vec::new() }
);

bi_struct!(EmbeddedResource {
    annotations: opt,
    meta: pass,
    resource: into,
    type_: into,
});

bi_enum!(ContentBlock {
    TextContent(into),
    ImageContent(into),
    AudioContent(into),
    ResourceLink(into),
    EmbeddedResource(into),
});

// ---- tools ---------------------------------------------------------------------

bi_tool_schema!(ToolInputSchema, ToolOutputSchema);

bi_struct!(
    /// Drops `icons` and `execution`. `execution` carries a tool's task
    /// support, and `2025-06-18` has no Tasks at all — a client on it could not
    /// act on the field even if it were sent.
    Tool {
        extra: extra,
        annotations: opt,
        description: pass,
        input_schema: into,
        meta: pass,
        name: pass,
        output_schema: opt,
        title: pass,
    }
    v11_only {
        execution: None,
        icons: Vec::new(),
    }
);

// ---- resources -----------------------------------------------------------------

bi_struct!(
    /// Drops `icons`.
    Resource {
        extra: extra,
        annotations: opt,
        description: pass,
        meta: pass,
        mime_type: pass,
        name: pass,
        size: pass,
        title: pass,
        uri: pass,
    }
    v11_only { icons: Vec::new() }
);

bi_struct!(
    /// Drops `icons`.
    ResourceTemplate {
        extra: extra,
        annotations: opt,
        description: pass,
        meta: pass,
        mime_type: pass,
        name: pass,
        title: pass,
        uri_template: pass,
    }
    v11_only { icons: Vec::new() }
);

// ---- prompts -------------------------------------------------------------------

bi_struct!(PromptArgument {
    description: pass,
    name: pass,
    required: pass,
    title: pass,
});

bi_struct!(
    /// Drops `icons`.
    Prompt {
        extra: extra,
        arguments: vec,
        description: pass,
        meta: pass,
        name: pass,
        title: pass,
    }
    v11_only { icons: Vec::new() }
);

bi_struct!(PromptMessage {
    content: into,
    role: into,
});

// ---- results -------------------------------------------------------------------

bi_struct!(ListToolsResult {
    extra: extra,
    meta: pass,
    next_cursor: pass,
    tools: vec,
});

bi_struct!(CallToolResult {
    extra: extra,
    content: vec,
    is_error: pass,
    meta: pass,
    structured_content: opt,
});

bi_struct!(ListResourcesResult {
    extra: extra,
    meta: pass,
    next_cursor: pass,
    resources: vec,
});

bi_struct!(ListResourceTemplatesResult {
    extra: extra,
    meta: pass,
    next_cursor: pass,
    resource_templates: vec,
});

bi_struct!(ReadResourceResult {
    extra: extra,
    contents: vec,
    meta: pass,
});

bi_struct!(ListPromptsResult {
    extra: extra,
    meta: pass,
    next_cursor: pass,
    prompts: vec,
});

bi_struct!(GetPromptResult {
    extra: extra,
    description: pass,
    messages: vec,
    meta: pass,
});

bi_struct!(CompleteResultCompletion {
    has_more: pass,
    total: pass,
    values: pass,
});

bi_struct!(CompleteResult {
    extra: extra,
    completion: into,
    meta: pass,
});

// ---- handshake -----------------------------------------------------------------

bi_struct!(
    /// Drops `description`, `icons`, and `websiteUrl` — all `2025-11-25`
    /// additions to `Implementation`.
    Implementation {
        extra: extra,
        name: pass,
        title: pass,
        version: pass,
    }
    v11_only {
        description: None,
        icons: Vec::new(),
        website_url: None,
    }
);

bi_struct!(ServerCapabilitiesPrompts { list_changed: pass });

bi_struct!(ServerCapabilitiesResources {
    list_changed: pass,
    subscribe: pass,
});

bi_struct!(ServerCapabilitiesTools { list_changed: pass });

bi_struct!(
    /// Drops `tasks`: `2025-06-18` has no Tasks methods, so advertising the
    /// capability would invite calls the server can only answer `-32601`.
    ServerCapabilities {
        completions: opt,
        experimental: pass,
        logging: opt,
        prompts: opt,
        resources: opt,
        tools: opt,
    }
    v11_only { tasks: None }
);

bi_struct!(InitializeResult {
    extra: extra,
    capabilities: into,
    instructions: pass,
    meta: pass,
    protocol_version: pass,
    server_info: into,
});
