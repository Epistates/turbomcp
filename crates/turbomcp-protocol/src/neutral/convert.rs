use super::*;

// ---- neutral → 2026-07-28 wire conversions --------------------------------

impl From<Content> for v0728::ContentBlock {
    fn from(c: Content) -> Self {
        match c {
            Content::Text {
                text,
                annotations,
                meta,
            } => v0728::ContentBlock::TextContent(v0728::TextContent {
                annotations: annotations.map(Into::into),
                meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                text,
                type_: v0728::TextContentType::Text,
            }),
            Content::Image {
                data,
                mime_type,
                annotations,
                meta,
            } => v0728::ContentBlock::ImageContent(v0728::ImageContent {
                annotations: annotations.map(Into::into),
                data,
                meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                mime_type,
                type_: v0728::ImageContentType::Image,
            }),
            Content::Audio {
                data,
                mime_type,
                annotations,
                meta,
            } => v0728::ContentBlock::AudioContent(v0728::AudioContent {
                annotations: annotations.map(Into::into),
                data,
                meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                mime_type,
                type_: v0728::AudioContentType::Audio,
            }),
            Content::Resource {
                contents,
                annotations,
                meta,
            } => v0728::ContentBlock::EmbeddedResource(v0728::EmbeddedResource {
                annotations: annotations.map(Into::into),
                meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                resource: contents.embedded().into(),
                type_: v0728::EmbeddedResourceType::Resource,
            }),
            Content::ResourceLink(r) => {
                let r = *r;
                v0728::ContentBlock::ResourceLink(v0728::ResourceLink {
                    annotations: r.annotations.map(Into::into),
                    description: r.description,
                    icons: r.icons.into_iter().map(Into::into).collect(),
                    meta: (!r.meta.is_empty()).then_some(v0728::MetaObject(r.meta)),
                    mime_type: r.mime_type,
                    name: r.name,
                    size: r.size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
                    title: r.title,
                    type_: v0728::ResourceLinkType::ResourceLink,
                    uri: r.uri,
                })
            }
        }
    }
}

fn into_v0728_input_schema(schema: Value) -> v0728::ToolInputSchema {
    let empty = || v0728::ToolInputSchema {
        schema: None,
        type_: "object".to_string(),
        extra: Map::new(),
    };
    let Value::Object(map) = object_root(schema) else {
        return empty();
    };
    let mut schema = None;
    let mut type_ = None;
    let mut extra = Map::new();
    for (k, v) in map {
        match k.as_str() {
            "$schema" => match v {
                Value::Null => {}
                Value::String(s) => schema = Some(s),
                _ => return empty(),
            },
            "type" => {
                if let Value::String(s) = v {
                    type_ = Some(s);
                }
            }
            _ => {
                extra.insert(k, v);
            }
        }
    }
    v0728::ToolInputSchema {
        schema,
        type_: type_.unwrap_or_else(|| "object".to_string()),
        extra,
    }
}

fn into_v0728_output_schema(value: Value) -> Option<v0728::ToolOutputSchema> {
    let Value::Object(map) = value else {
        return None;
    };
    let mut schema = None;
    let mut extra = Map::new();
    for (k, v) in map {
        if k == "$schema" {
            match v {
                Value::Null => {}
                Value::String(s) => schema = Some(s),
                _ => return None,
            }
        } else {
            extra.insert(k, v);
        }
    }
    Some(v0728::ToolOutputSchema { schema, extra })
}

fn v0728_input_schema_to_value(s: v0728::ToolInputSchema) -> Value {
    let mut map = s.extra;
    if let Some(schema) = s.schema {
        map.insert("$schema".to_string(), Value::String(schema));
    }
    map.insert("type".to_string(), Value::String(s.type_));
    Value::Object(map)
}

fn v0728_output_schema_to_value(s: v0728::ToolOutputSchema) -> Value {
    let mut map = s.extra;
    if let Some(schema) = s.schema {
        map.insert("$schema".to_string(), Value::String(schema));
    }
    Value::Object(map)
}

impl From<Tool> for v0728::Tool {
    fn from(t: Tool) -> Self {
        // Move the neutral schema map directly into the typed wrapper with its
        // root spelled `type: "object"`, avoiding a serde round-trip over the
        // entire schema tree. Only a value the wrapper still can't hold (a
        // non-string `$schema`) falls back to an empty object schema.
        let input_schema = into_v0728_input_schema(t.input_schema);
        v0728::Tool {
            extra: undeclared(t.extra, v0728::Tool::DECLARED),
            annotations: t.annotations.map(Into::into),
            description: t.description,
            icons: t.icons.into_iter().map(Into::into).collect(),
            input_schema,
            meta: (!t.meta.is_empty()).then_some(v0728::MetaObject(t.meta)),
            name: t.name,
            // The draft `ToolOutputSchema` is a permissive bag ($schema + a
            // flattened `extra`), so any JSON Schema object converts directly.
            output_schema: t.output_schema.and_then(into_v0728_output_schema),
            title: t.title,
        }
    }
}

impl From<ToolAnnotations> for v0728::ToolAnnotations {
    fn from(a: ToolAnnotations) -> Self {
        v0728::ToolAnnotations {
            destructive_hint: a.destructive_hint,
            idempotent_hint: a.idempotent_hint,
            open_world_hint: a.open_world_hint,
            read_only_hint: a.read_only_hint,
            title: a.title,
        }
    }
}

impl From<Icon> for v0728::Icon {
    fn from(i: Icon) -> Self {
        v0728::Icon {
            mime_type: i.mime_type,
            sizes: i.sizes,
            src: i.src,
            // A theme this wire can't name suits neither, so it says nothing.
            theme: i.theme.and_then(|t| match t {
                IconTheme::Light => Some(v0728::IconTheme::Light),
                IconTheme::Dark => Some(v0728::IconTheme::Dark),
                _ => None,
            }),
        }
    }
}

impl From<SubscriptionFilter> for v0728::SubscriptionFilter {
    fn from(f: SubscriptionFilter) -> Self {
        // The wire models each flag as `Option<bool>` where absent means "not
        // requested"; send `Some(true)` only for what was asked for, so the
        // filter on the wire says exactly what the caller meant.
        v0728::SubscriptionFilter {
            tools_list_changed: f.tools_list_changed.then_some(true),
            resources_list_changed: f.resources_list_changed.then_some(true),
            prompts_list_changed: f.prompts_list_changed.then_some(true),
            resource_subscriptions: f.resource_subscriptions,
        }
    }
}

impl From<v0728::SubscriptionFilter> for SubscriptionFilter {
    fn from(f: v0728::SubscriptionFilter) -> Self {
        SubscriptionFilter {
            tools_list_changed: f.tools_list_changed.unwrap_or(false),
            resources_list_changed: f.resources_list_changed.unwrap_or(false),
            prompts_list_changed: f.prompts_list_changed.unwrap_or(false),
            resource_subscriptions: f.resource_subscriptions,
            extension_notifications: Map::new(),
        }
    }
}

/// A result's `_meta` as sent: without any MCP-reserved prefix
/// (`io.modelcontextprotocol/`, `modelcontextprotocol.io/`, `mcp.io/`, etc.),
/// which the framework owns and sets itself (a handler, or an upstream relayed
/// through a gateway, must not forge `serverInfo` or `related-task`).
fn outgoing_meta(mut meta: Map<String, Value>) -> Map<String, Value> {
    meta.retain(|key, _| !turbomcp_core::meta::is_reserved_mcp_prefix(key));
    meta
}

/// [`outgoing_meta`] in the `2026-07-28` result shape.
/// `extra` without the keys `declared` names. A key the target revision
/// declares is its field's to write; written again from `extra` it would
/// appear in the object twice (a `2025-06-18` peer's `icons`, unknown on its
/// wire, re-sent on `2025-11-25`, where it is a field).
pub(crate) fn undeclared(mut extra: Map<String, Value>, declared: &[&str]) -> Map<String, Value> {
    extra.retain(|key, _| !declared.contains(&key.as_str()));
    extra
}

fn result_meta(meta: Map<String, Value>) -> Option<v0728::ResultMetaObject> {
    let meta = outgoing_meta(meta);
    (!meta.is_empty()).then_some(v0728::ResultMetaObject {
        io_modelcontextprotocol_server_info: None,
        extra: meta,
    })
}

/// A received result's `_meta`, every key included. Moves `extra` directly
/// rather than round-tripping through `serde_json::to_value` so large `_meta`
/// maps are never cloned.
fn incoming_meta(meta: Option<v0728::ResultMetaObject>) -> Map<String, Value> {
    let Some(mut m) = meta else {
        return Map::new();
    };
    if let Some(info) = m.io_modelcontextprotocol_server_info
        && let Ok(val) = serde_json::to_value(info)
    {
        m.extra
            .insert(turbomcp_core::meta::keys::SERVER_INFO.to_string(), val);
    }
    m.extra
}

impl From<ListToolsResult> for v0728::ListToolsResult {
    fn from(r: ListToolsResult) -> Self {
        let cache = r.cache.unwrap_or(CachePolicy::NO_CACHE);
        v0728::ListToolsResult {
            extra: undeclared(r.extra, v0728::ListToolsResult::DECLARED),
            cache_scope: match cache.scope {
                CacheScope::Public => v0728::ListToolsResultCacheScope::Public,
                CacheScope::Private => v0728::ListToolsResultCacheScope::Private,
            },
            meta: result_meta(r.meta),
            next_cursor: r.next_cursor,
            result_type: result_type::COMPLETE.to_string(),
            tools: r.tools.into_iter().map(Into::into).collect(),
            ttl_ms: cache.ttl_ms,
        }
    }
}

impl From<CallToolResult> for v0728::CallToolResult {
    fn from(r: CallToolResult) -> Self {
        v0728::CallToolResult {
            extra: undeclared(r.extra, v0728::CallToolResult::DECLARED),
            content: r.content.into_iter().map(Into::into).collect(),
            is_error: Some(r.is_error),
            meta: result_meta(r.meta),
            result_type: result_type::COMPLETE.to_string(),
            structured_content: r.structured_content,
        }
    }
}

// resources

impl From<Resource> for v0728::Resource {
    fn from(r: Resource) -> Self {
        v0728::Resource {
            extra: undeclared(r.extra, v0728::Resource::DECLARED),
            annotations: r.annotations.map(Into::into),
            description: r.description,
            icons: r.icons.into_iter().map(Into::into).collect(),
            meta: (!r.meta.is_empty()).then_some(v0728::MetaObject(r.meta)),
            mime_type: r.mime_type,
            name: r.name,
            size: r.size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
            title: r.title,
            uri: r.uri,
        }
    }
}

impl From<Annotations> for v0728::Annotations {
    fn from(a: Annotations) -> Self {
        v0728::Annotations {
            audience: a.audience.into_iter().map(Into::into).collect(),
            last_modified: a.last_modified,
            priority: a.priority.filter(|p| p.is_finite()),
        }
    }
}

impl From<ResourceContents> for v0728::ReadResourceResultContentsItem {
    fn from(c: ResourceContents) -> Self {
        match c {
            ResourceContents::Text {
                uri,
                mime_type,
                text,
                meta,
            } => v0728::ReadResourceResultContentsItem::TextResourceContents(
                v0728::TextResourceContents {
                    meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                    mime_type,
                    text,
                    uri,
                },
            ),
            ResourceContents::Blob {
                uri,
                mime_type,
                blob,
                meta,
            } => v0728::ReadResourceResultContentsItem::BlobResourceContents(
                v0728::BlobResourceContents {
                    blob,
                    meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                    mime_type,
                    uri,
                },
            ),
        }
    }
}

impl From<ResourceContents> for v0728::EmbeddedResourceResource {
    fn from(c: ResourceContents) -> Self {
        match c {
            ResourceContents::Text {
                uri,
                mime_type,
                text,
                meta,
            } => {
                v0728::EmbeddedResourceResource::TextResourceContents(v0728::TextResourceContents {
                    meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                    mime_type,
                    text,
                    uri,
                })
            }
            ResourceContents::Blob {
                uri,
                mime_type,
                blob,
                meta,
            } => {
                v0728::EmbeddedResourceResource::BlobResourceContents(v0728::BlobResourceContents {
                    blob,
                    meta: (!meta.is_empty()).then_some(v0728::MetaObject(meta)),
                    mime_type,
                    uri,
                })
            }
        }
    }
}

impl From<ListResourcesResult> for v0728::ListResourcesResult {
    fn from(r: ListResourcesResult) -> Self {
        let cache = r.cache.unwrap_or(CachePolicy::NO_CACHE);
        v0728::ListResourcesResult {
            extra: undeclared(r.extra, v0728::ListResourcesResult::DECLARED),
            cache_scope: match cache.scope {
                CacheScope::Public => v0728::ListResourcesResultCacheScope::Public,
                CacheScope::Private => v0728::ListResourcesResultCacheScope::Private,
            },
            meta: result_meta(r.meta),
            next_cursor: r.next_cursor,
            resources: r.resources.into_iter().map(Into::into).collect(),
            result_type: result_type::COMPLETE.to_string(),
            ttl_ms: cache.ttl_ms,
        }
    }
}

impl From<ReadResourceResult> for v0728::ReadResourceResult {
    fn from(r: ReadResourceResult) -> Self {
        let cache = r.cache.unwrap_or(CachePolicy::NO_CACHE);
        v0728::ReadResourceResult {
            extra: undeclared(r.extra, v0728::ReadResourceResult::DECLARED),
            cache_scope: match cache.scope {
                CacheScope::Public => v0728::ReadResourceResultCacheScope::Public,
                CacheScope::Private => v0728::ReadResourceResultCacheScope::Private,
            },
            contents: r.contents.into_iter().map(Into::into).collect(),
            meta: result_meta(r.meta),
            result_type: result_type::COMPLETE.to_string(),
            ttl_ms: cache.ttl_ms,
        }
    }
}

impl From<ResourceTemplate> for v0728::ResourceTemplate {
    fn from(t: ResourceTemplate) -> Self {
        v0728::ResourceTemplate {
            extra: undeclared(t.extra, v0728::ResourceTemplate::DECLARED),
            annotations: t.annotations.map(Into::into),
            description: t.description,
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: (!t.meta.is_empty()).then_some(v0728::MetaObject(t.meta)),
            mime_type: t.mime_type,
            name: t.name,
            title: t.title,
            uri_template: t.uri_template,
        }
    }
}

impl From<ListResourceTemplatesResult> for v0728::ListResourceTemplatesResult {
    fn from(r: ListResourceTemplatesResult) -> Self {
        let cache = r.cache.unwrap_or(CachePolicy::NO_CACHE);
        v0728::ListResourceTemplatesResult {
            extra: undeclared(r.extra, v0728::ListResourceTemplatesResult::DECLARED),
            cache_scope: match cache.scope {
                CacheScope::Public => v0728::ListResourceTemplatesResultCacheScope::Public,
                CacheScope::Private => v0728::ListResourceTemplatesResultCacheScope::Private,
            },
            meta: result_meta(r.meta),
            next_cursor: r.next_cursor,
            resource_templates: r.resource_templates.into_iter().map(Into::into).collect(),
            result_type: result_type::COMPLETE.to_string(),
            ttl_ms: cache.ttl_ms,
        }
    }
}

// prompts

impl From<Role> for v0728::Role {
    fn from(r: Role) -> Self {
        match r {
            Role::User => v0728::Role::User,
            Role::Assistant => v0728::Role::Assistant,
        }
    }
}

impl From<PromptArgument> for v0728::PromptArgument {
    fn from(a: PromptArgument) -> Self {
        v0728::PromptArgument {
            description: a.description,
            name: a.name,
            required: Some(a.required),
            title: a.title,
        }
    }
}

impl From<Prompt> for v0728::Prompt {
    fn from(p: Prompt) -> Self {
        v0728::Prompt {
            extra: undeclared(p.extra, v0728::Prompt::DECLARED),
            arguments: p.arguments.into_iter().map(Into::into).collect(),
            description: p.description,
            icons: p.icons.into_iter().map(Into::into).collect(),
            meta: (!p.meta.is_empty()).then_some(v0728::MetaObject(p.meta)),
            name: p.name,
            title: p.title,
        }
    }
}

impl From<PromptMessage> for v0728::PromptMessage {
    fn from(m: PromptMessage) -> Self {
        v0728::PromptMessage {
            content: m.content.into(),
            role: m.role.into(),
        }
    }
}

impl From<ListPromptsResult> for v0728::ListPromptsResult {
    fn from(r: ListPromptsResult) -> Self {
        let cache = r.cache.unwrap_or(CachePolicy::NO_CACHE);
        v0728::ListPromptsResult {
            extra: undeclared(r.extra, v0728::ListPromptsResult::DECLARED),
            cache_scope: match cache.scope {
                CacheScope::Public => v0728::ListPromptsResultCacheScope::Public,
                CacheScope::Private => v0728::ListPromptsResultCacheScope::Private,
            },
            meta: result_meta(r.meta),
            next_cursor: r.next_cursor,
            prompts: r.prompts.into_iter().map(Into::into).collect(),
            result_type: result_type::COMPLETE.to_string(),
            ttl_ms: cache.ttl_ms,
        }
    }
}

impl From<GetPromptResult> for v0728::GetPromptResult {
    fn from(r: GetPromptResult) -> Self {
        v0728::GetPromptResult {
            extra: undeclared(r.extra, v0728::GetPromptResult::DECLARED),
            description: r.description,
            messages: r.messages.into_iter().map(Into::into).collect(),
            meta: result_meta(r.meta),
            result_type: result_type::COMPLETE.to_string(),
        }
    }
}

// completions

impl From<CompleteResult> for v0728::CompleteResult {
    fn from(r: CompleteResult) -> Self {
        let r = r.capped();
        v0728::CompleteResult {
            extra: undeclared(r.extra, v0728::CompleteResult::DECLARED),
            completion: v0728::CompleteResultCompletion {
                has_more: r.has_more,
                total: r.total.map(i64::from),
                values: r.values,
            },
            meta: result_meta(r.meta),
            result_type: result_type::COMPLETE.to_string(),
        }
    }
}

// ---- neutral → 2025-11-25 wire conversions ------------------------------------
//
// The legacy mirror of the draft conversions above. Differences from the draft
// wire that these conversions absorb so handlers never see them:
// - no `resultType` / `cacheScope` / `ttlMs` (the draft's caching envelope
//   doesn't exist in 2025-11-25);
// - `_meta` is a plain map (skipped when empty), not an `Option`;
// - `CallToolResult.structuredContent` is an *object* by schema, so a neutral
//   non-object `structured_content` value cannot be represented and is dropped
//   (the draft wire keeps any JSON value — see `From<CallToolResult>` below);
// - `ToolInputSchema` declares only `properties`/`required`/`$schema`/`type`;
//   any other top-level keyword a handler put in `input_schema` rides its
//   flattened `extra` and survives conversion. Only a root that isn't an
//   object schema falls back to `{"type":"object"}`.

impl From<Content> for legacy::ContentBlock {
    fn from(c: Content) -> Self {
        match c {
            Content::Text {
                text,
                annotations,
                meta,
            } => legacy::ContentBlock::TextContent(legacy::TextContent {
                annotations: annotations.map(Into::into),
                meta,
                text,
                type_: legacy::TextContentType::Text,
            }),
            Content::Image {
                data,
                mime_type,
                annotations,
                meta,
            } => legacy::ContentBlock::ImageContent(legacy::ImageContent {
                annotations: annotations.map(Into::into),
                data,
                meta,
                mime_type,
                type_: legacy::ImageContentType::Image,
            }),
            Content::Audio {
                data,
                mime_type,
                annotations,
                meta,
            } => legacy::ContentBlock::AudioContent(legacy::AudioContent {
                annotations: annotations.map(Into::into),
                data,
                meta,
                mime_type,
                type_: legacy::AudioContentType::Audio,
            }),
            Content::Resource {
                contents,
                annotations,
                meta,
            } => legacy::ContentBlock::EmbeddedResource(legacy::EmbeddedResource {
                annotations: annotations.map(Into::into),
                meta,
                resource: contents.embedded().into(),
                type_: legacy::EmbeddedResourceType::Resource,
            }),
            Content::ResourceLink(r) => {
                let r = *r;
                legacy::ContentBlock::ResourceLink(legacy::ResourceLink {
                    annotations: r.annotations.map(Into::into),
                    description: r.description,
                    icons: r.icons.into_iter().map(Into::into).collect(),
                    meta: r.meta,
                    mime_type: r.mime_type,
                    name: r.name,
                    size: r.size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
                    title: r.title,
                    type_: legacy::ResourceLinkType::ResourceLink,
                    uri: r.uri,
                })
            }
        }
    }
}

impl From<TaskSupport> for legacy::ToolExecutionTaskSupport {
    fn from(ts: TaskSupport) -> Self {
        match ts {
            TaskSupport::Forbidden => legacy::ToolExecutionTaskSupport::Forbidden,
            TaskSupport::Optional => legacy::ToolExecutionTaskSupport::Optional,
            TaskSupport::Required => legacy::ToolExecutionTaskSupport::Required,
        }
    }
}

impl From<legacy::ToolExecutionTaskSupport> for TaskSupport {
    fn from(ts: legacy::ToolExecutionTaskSupport) -> Self {
        match ts {
            legacy::ToolExecutionTaskSupport::Forbidden => TaskSupport::Forbidden,
            legacy::ToolExecutionTaskSupport::Optional => TaskSupport::Optional,
            legacy::ToolExecutionTaskSupport::Required => TaskSupport::Required,
        }
    }
}

/// Spell boolean property subschemas as the objects that mean the same thing.
///
/// JSON Schema allows `true`/`false` anywhere a schema goes, and schemars emits
/// `true` for a `serde_json::Value` field. The `2025-06-18` and `2025-11-25`
/// schemas type each entry of a tool schema's top-level `properties` as an
/// object, so `true` would be schema-invalid there; `{}` accepts everything and
/// `{"not": {}}` nothing, exactly as the booleans do.
fn object_property_schemas(mut schema: Value) -> Value {
    if let Some(Value::Object(props)) = schema.get_mut("properties") {
        for subschema in props.values_mut() {
            match subschema {
                Value::Bool(true) => *subschema = Value::Object(Map::new()),
                Value::Bool(false) => *subschema = serde_json::json!({ "not": {} }),
                _ => {}
            }
        }
    }
    schema
}

struct LegacySchemaFields {
    properties: Option<legacy::JsonObject>,
    required: Vec<String>,
    schema: Option<String>,
    type_: String,
    extra: Map<String, Value>,
}

fn split_legacy_schema_fields(map: Map<String, Value>) -> Option<LegacySchemaFields> {
    let mut properties = None;
    let mut required = Vec::new();
    let mut schema = None;
    let mut type_ = None;
    let mut extra = Map::new();
    for (k, v) in map {
        match k.as_str() {
            "properties" => match v {
                Value::Null => {}
                Value::Object(obj) => properties = Some(legacy::JsonObject(obj)),
                _ => return None,
            },
            "required" => match v {
                Value::Null => {}
                Value::Array(arr) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        match item {
                            Value::String(s) => out.push(s),
                            _ => return None,
                        }
                    }
                    required = out;
                }
                _ => return None,
            },
            "$schema" => match v {
                Value::Null => {}
                Value::String(s) => schema = Some(s),
                _ => return None,
            },
            "type" => match v {
                Value::String(s) => type_ = Some(s),
                _ => return None,
            },
            _ => {
                extra.insert(k, v);
            }
        }
    }
    Some(LegacySchemaFields {
        properties,
        required,
        schema,
        type_: type_?,
        extra,
    })
}

fn into_legacy_input_schema(schema: Value) -> legacy::ToolInputSchema {
    let empty = || legacy::ToolInputSchema {
        properties: None,
        required: Vec::new(),
        schema: None,
        type_: "object".to_string(),
        extra: Map::new(),
    };
    let Value::Object(map) = object_property_schemas(object_root(schema)) else {
        return empty();
    };
    let Some(fields) = split_legacy_schema_fields(map) else {
        return empty();
    };
    legacy::ToolInputSchema {
        properties: fields.properties,
        required: fields.required,
        schema: fields.schema,
        type_: fields.type_,
        extra: fields.extra,
    }
}

fn into_legacy_output_schema(value: Value) -> Option<legacy::ToolOutputSchema> {
    let Value::Object(map) = object_property_schemas(value) else {
        return None;
    };
    let fields = split_legacy_schema_fields(map)?;
    (fields.type_ == "object").then_some(legacy::ToolOutputSchema {
        properties: fields.properties,
        required: fields.required,
        schema: fields.schema,
        type_: fields.type_,
        extra: fields.extra,
    })
}

fn legacy_input_schema_to_value(s: legacy::ToolInputSchema) -> Value {
    let mut map = s.extra;
    if let Some(props) = s.properties {
        map.insert("properties".to_string(), Value::Object(props.0));
    }
    if !s.required.is_empty() {
        map.insert(
            "required".to_string(),
            Value::Array(s.required.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(schema) = s.schema {
        map.insert("$schema".to_string(), Value::String(schema));
    }
    map.insert("type".to_string(), Value::String(s.type_));
    Value::Object(map)
}

fn legacy_output_schema_to_value(s: legacy::ToolOutputSchema) -> Value {
    let mut map = s.extra;
    if let Some(props) = s.properties {
        map.insert("properties".to_string(), Value::Object(props.0));
    }
    if !s.required.is_empty() {
        map.insert(
            "required".to_string(),
            Value::Array(s.required.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(schema) = s.schema {
        map.insert("$schema".to_string(), Value::String(schema));
    }
    map.insert("type".to_string(), Value::String(s.type_));
    Value::Object(map)
}

impl From<Tool> for legacy::Tool {
    fn from(t: Tool) -> Self {
        // Move the neutral JSON Schema map into the legacy wrapper with its
        // root spelled `type: "object"`; a value the wrapper can't hold (a
        // non-object `properties`) falls back to an empty object schema. `execution`
        // (task support) is left unset here — the dispatcher patches it when
        // the server has Tasks enabled, since a pure conversion can't know.
        let input_schema = into_legacy_input_schema(t.input_schema);
        legacy::Tool {
            extra: undeclared(t.extra, legacy::Tool::DECLARED),
            annotations: t.annotations.map(Into::into),
            description: t.description,
            // A declared `#[tool(task)]` sets per-tool task support; otherwise
            // left unset for the dispatcher to patch under a global Tasks policy.
            execution: t.task_support.map(|ts| legacy::ToolExecution {
                task_support: Some(ts.into()),
            }),
            icons: t.icons.into_iter().map(Into::into).collect(),
            input_schema,
            meta: t.meta,
            name: t.name,
            // The legacy `ToolOutputSchema` requires `type: "object"` literally
            // — but the generated `type_` is a plain `String`, so a schema like
            // `{"type":"array"}` (from `-> Json<Vec<T>>`, legal on 2026-07-28
            // where outputSchema is any JSON Schema) converts and would be
            // re-emitted verbatim onto a wire that forbids it.
            //
            // Worse, it would be advertised and then unsatisfiable: the
            // `CallToolResult` conversion below can only carry an *object*
            // `structuredContent`, so a non-object result is dropped and the
            // tool breaks "Servers MUST provide structured results that conform
            // to this schema". Dropping the advertisement is the honest
            // step-down — on this wire the tool returns its text mirror only.
            output_schema: t.output_schema.and_then(into_legacy_output_schema),
            title: t.title,
        }
    }
}

impl From<ToolAnnotations> for legacy::ToolAnnotations {
    fn from(a: ToolAnnotations) -> Self {
        legacy::ToolAnnotations {
            destructive_hint: a.destructive_hint,
            idempotent_hint: a.idempotent_hint,
            open_world_hint: a.open_world_hint,
            read_only_hint: a.read_only_hint,
            title: a.title,
        }
    }
}

impl From<Icon> for legacy::Icon {
    fn from(i: Icon) -> Self {
        legacy::Icon {
            mime_type: i.mime_type,
            sizes: i.sizes,
            src: i.src,
            // A theme this wire can't name suits neither, so it says nothing.
            theme: i.theme.and_then(|t| match t {
                IconTheme::Light => Some(legacy::IconTheme::Light),
                IconTheme::Dark => Some(legacy::IconTheme::Dark),
                _ => None,
            }),
        }
    }
}

impl From<ListToolsResult> for legacy::ListToolsResult {
    fn from(r: ListToolsResult) -> Self {
        legacy::ListToolsResult {
            extra: undeclared(r.extra, legacy::ListToolsResult::DECLARED),
            meta: outgoing_meta(r.meta),
            next_cursor: r.next_cursor,
            tools: r.tools.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<CallToolResult> for legacy::CallToolResult {
    fn from(r: CallToolResult) -> Self {
        // The legacy wire requires `structuredContent` to be a JSON object;
        // a non-object neutral value is dropped (documented above).
        let structured_content = match r.structured_content {
            Some(Value::Object(map)) => Some(legacy::JsonObject(map)),
            _ => None,
        };
        legacy::CallToolResult {
            extra: undeclared(r.extra, legacy::CallToolResult::DECLARED),
            content: r.content.into_iter().map(Into::into).collect(),
            is_error: Some(r.is_error),
            meta: outgoing_meta(r.meta),
            structured_content,
        }
    }
}

// resources

impl From<Resource> for legacy::Resource {
    fn from(r: Resource) -> Self {
        legacy::Resource {
            extra: undeclared(r.extra, legacy::Resource::DECLARED),
            annotations: r.annotations.map(Into::into),
            description: r.description,
            icons: r.icons.into_iter().map(Into::into).collect(),
            meta: r.meta,
            mime_type: r.mime_type,
            name: r.name,
            size: r.size.map(|s| i64::try_from(s).unwrap_or(i64::MAX)),
            title: r.title,
            uri: r.uri,
        }
    }
}

impl From<Annotations> for legacy::Annotations {
    fn from(a: Annotations) -> Self {
        legacy::Annotations {
            audience: a.audience.into_iter().map(Into::into).collect(),
            last_modified: a.last_modified,
            priority: a.priority.filter(|p| p.is_finite()),
        }
    }
}

impl From<ResourceContents> for legacy::ReadResourceResultContentsItem {
    fn from(c: ResourceContents) -> Self {
        match c {
            ResourceContents::Text {
                uri,
                mime_type,
                text,
                meta,
            } => legacy::ReadResourceResultContentsItem::TextResourceContents(
                legacy::TextResourceContents {
                    meta,
                    mime_type,
                    text,
                    uri,
                },
            ),
            ResourceContents::Blob {
                uri,
                mime_type,
                blob,
                meta,
            } => legacy::ReadResourceResultContentsItem::BlobResourceContents(
                legacy::BlobResourceContents {
                    blob,
                    meta,
                    mime_type,
                    uri,
                },
            ),
        }
    }
}

impl From<ResourceContents> for legacy::EmbeddedResourceResource {
    fn from(c: ResourceContents) -> Self {
        match c {
            ResourceContents::Text {
                uri,
                mime_type,
                text,
                meta,
            } => legacy::EmbeddedResourceResource::TextResourceContents(
                legacy::TextResourceContents {
                    meta,
                    mime_type,
                    text,
                    uri,
                },
            ),
            ResourceContents::Blob {
                uri,
                mime_type,
                blob,
                meta,
            } => legacy::EmbeddedResourceResource::BlobResourceContents(
                legacy::BlobResourceContents {
                    blob,
                    meta,
                    mime_type,
                    uri,
                },
            ),
        }
    }
}

impl From<ListResourcesResult> for legacy::ListResourcesResult {
    fn from(r: ListResourcesResult) -> Self {
        legacy::ListResourcesResult {
            extra: undeclared(r.extra, legacy::ListResourcesResult::DECLARED),
            meta: outgoing_meta(r.meta),
            next_cursor: r.next_cursor,
            resources: r.resources.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<ReadResourceResult> for legacy::ReadResourceResult {
    fn from(r: ReadResourceResult) -> Self {
        legacy::ReadResourceResult {
            extra: undeclared(r.extra, legacy::ReadResourceResult::DECLARED),
            contents: r.contents.into_iter().map(Into::into).collect(),
            meta: outgoing_meta(r.meta),
        }
    }
}

impl From<ResourceTemplate> for legacy::ResourceTemplate {
    fn from(t: ResourceTemplate) -> Self {
        legacy::ResourceTemplate {
            extra: undeclared(t.extra, legacy::ResourceTemplate::DECLARED),
            annotations: t.annotations.map(Into::into),
            description: t.description,
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: t.meta,
            mime_type: t.mime_type,
            name: t.name,
            title: t.title,
            uri_template: t.uri_template,
        }
    }
}

impl From<ListResourceTemplatesResult> for legacy::ListResourceTemplatesResult {
    fn from(r: ListResourceTemplatesResult) -> Self {
        legacy::ListResourceTemplatesResult {
            extra: undeclared(r.extra, legacy::ListResourceTemplatesResult::DECLARED),
            meta: outgoing_meta(r.meta),
            next_cursor: r.next_cursor,
            resource_templates: r.resource_templates.into_iter().map(Into::into).collect(),
        }
    }
}

// prompts

impl From<Role> for legacy::Role {
    fn from(r: Role) -> Self {
        match r {
            Role::User => legacy::Role::User,
            Role::Assistant => legacy::Role::Assistant,
        }
    }
}

impl From<PromptArgument> for legacy::PromptArgument {
    fn from(a: PromptArgument) -> Self {
        legacy::PromptArgument {
            description: a.description,
            name: a.name,
            required: Some(a.required),
            title: a.title,
        }
    }
}

impl From<Prompt> for legacy::Prompt {
    fn from(p: Prompt) -> Self {
        legacy::Prompt {
            extra: undeclared(p.extra, legacy::Prompt::DECLARED),
            arguments: p.arguments.into_iter().map(Into::into).collect(),
            description: p.description,
            icons: p.icons.into_iter().map(Into::into).collect(),
            meta: p.meta,
            name: p.name,
            title: p.title,
        }
    }
}

impl From<PromptMessage> for legacy::PromptMessage {
    fn from(m: PromptMessage) -> Self {
        legacy::PromptMessage {
            content: m.content.into(),
            role: m.role.into(),
        }
    }
}

impl From<ListPromptsResult> for legacy::ListPromptsResult {
    fn from(r: ListPromptsResult) -> Self {
        legacy::ListPromptsResult {
            extra: undeclared(r.extra, legacy::ListPromptsResult::DECLARED),
            meta: outgoing_meta(r.meta),
            next_cursor: r.next_cursor,
            prompts: r.prompts.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<GetPromptResult> for legacy::GetPromptResult {
    fn from(r: GetPromptResult) -> Self {
        legacy::GetPromptResult {
            extra: undeclared(r.extra, legacy::GetPromptResult::DECLARED),
            description: r.description,
            messages: r.messages.into_iter().map(Into::into).collect(),
            meta: outgoing_meta(r.meta),
        }
    }
}

// completions

impl From<CompleteResult> for legacy::CompleteResult {
    fn from(r: CompleteResult) -> Self {
        let r = r.capped();
        legacy::CompleteResult {
            extra: undeclared(r.extra, legacy::CompleteResult::DECLARED),
            completion: legacy::CompleteResultCompletion {
                has_more: r.has_more,
                total: r.total.map(i64::from),
                values: r.values,
            },
            meta: outgoing_meta(r.meta),
        }
    }
}

// ---- wire → neutral conversions (the client's inbound path) -------------------
//
// The inverse of every conversion above: a client deserializes a server's
// result into the negotiated version's wire type (codegenned, spec-exact) and
// narrows it to the neutral types. `_meta`, annotations, icons and undeclared
// keys (`extra`) come through, and `cacheScope`/`ttlMs` become the neutral
// `CachePolicy`. Only `resultType` is dropped: a neutral result is complete
// by construction.
//
// **Content is fully modeled.** Neutral `Content` covers every wire content
// block kind — text, image, audio, embedded resource, and resource link — so
// inbound conversion is total (no lossy JSON-text fallback).

impl From<v0728::ContentBlock> for Content {
    fn from(c: v0728::ContentBlock) -> Self {
        match c {
            v0728::ContentBlock::TextContent(t) => Content::Text {
                text: t.text,
                annotations: t.annotations.map(Into::into),
                meta: t.meta.map(|m| m.0).unwrap_or_default(),
            },
            v0728::ContentBlock::ImageContent(i) => Content::Image {
                data: i.data,
                mime_type: i.mime_type,
                annotations: i.annotations.map(Into::into),
                meta: i.meta.map(|m| m.0).unwrap_or_default(),
            },
            v0728::ContentBlock::AudioContent(a) => Content::Audio {
                data: a.data,
                mime_type: a.mime_type,
                annotations: a.annotations.map(Into::into),
                meta: a.meta.map(|m| m.0).unwrap_or_default(),
            },
            v0728::ContentBlock::EmbeddedResource(e) => Content::Resource {
                contents: e.resource.into(),
                annotations: e.annotations.map(Into::into),
                meta: e.meta.map(|m| m.0).unwrap_or_default(),
            },
            v0728::ContentBlock::ResourceLink(l) => Content::ResourceLink(Box::new(l.into())),
        }
    }
}

impl From<v0728::Tool> for Tool {
    fn from(t: v0728::Tool) -> Self {
        Tool {
            extra: t.extra,
            name: t.name,
            title: t.title,
            description: t.description,
            input_schema: v0728_input_schema_to_value(t.input_schema),
            output_schema: t.output_schema.map(v0728_output_schema_to_value),
            // The draft models Tasks as a server-directed extension, not a
            // per-tool wire field.
            task_support: None,
            deferred_task: false,
            annotations: t.annotations.map(Into::into),
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: t.meta.map(|m| m.0).unwrap_or_default(),
        }
    }
}

impl From<v0728::ToolAnnotations> for ToolAnnotations {
    fn from(a: v0728::ToolAnnotations) -> Self {
        ToolAnnotations {
            title: a.title,
            read_only_hint: a.read_only_hint,
            destructive_hint: a.destructive_hint,
            idempotent_hint: a.idempotent_hint,
            open_world_hint: a.open_world_hint,
        }
    }
}

impl From<v0728::Icon> for Icon {
    fn from(i: v0728::Icon) -> Self {
        let mut icon = Icon::new(i.src).with_sizes(i.sizes);
        icon.mime_type = i.mime_type;
        icon.theme = i.theme.map(|t| match t {
            v0728::IconTheme::Light => IconTheme::Light,
            v0728::IconTheme::Dark => IconTheme::Dark,
        });
        icon
    }
}

impl From<v0728::ListToolsResult> for ListToolsResult {
    fn from(r: v0728::ListToolsResult) -> Self {
        ListToolsResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            tools: r.tools.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: Some(CachePolicy::from_wire(
                r.ttl_ms,
                match r.cache_scope {
                    v0728::ListToolsResultCacheScope::Public => CacheScope::Public,
                    v0728::ListToolsResultCacheScope::Private => CacheScope::Private,
                },
            )),
        }
    }
}

impl From<v0728::CallToolResult> for CallToolResult {
    fn from(r: v0728::CallToolResult) -> Self {
        CallToolResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            content: r.content.into_iter().map(Into::into).collect(),
            is_error: r.is_error.unwrap_or(false),
            structured_content: r.structured_content,
        }
    }
}

impl From<v0728::Resource> for Resource {
    fn from(r: v0728::Resource) -> Self {
        Resource {
            extra: r.extra,
            uri: r.uri,
            name: r.name,
            title: r.title,
            description: r.description,
            mime_type: r.mime_type,
            // A negative size is no size at all, not a zero-byte resource.
            size: r.size.and_then(|s| u64::try_from(s).ok()),
            annotations: r.annotations.map(Into::into),
            icons: r.icons.into_iter().map(Into::into).collect(),
            meta: r.meta.map(|m| m.0).unwrap_or_default(),
        }
    }
}

impl From<v0728::Annotations> for Annotations {
    fn from(a: v0728::Annotations) -> Self {
        Annotations {
            audience: a.audience.into_iter().map(Into::into).collect(),
            priority: a.priority,
            last_modified: a.last_modified,
        }
    }
}

impl From<v0728::ResourceLink> for Resource {
    fn from(l: v0728::ResourceLink) -> Self {
        Resource {
            extra: Map::new(),
            uri: l.uri,
            name: l.name,
            title: l.title,
            description: l.description,
            mime_type: l.mime_type,
            size: l.size.and_then(|s| u64::try_from(s).ok()),
            annotations: l.annotations.map(Into::into),
            icons: l.icons.into_iter().map(Into::into).collect(),
            meta: l.meta.map(|m| m.0).unwrap_or_default(),
        }
    }
}

impl From<v0728::EmbeddedResourceResource> for ResourceContents {
    fn from(r: v0728::EmbeddedResourceResource) -> Self {
        match r {
            v0728::EmbeddedResourceResource::TextResourceContents(t) => ResourceContents::Text {
                uri: t.uri,
                mime_type: t.mime_type,
                text: t.text,
                meta: t.meta.map(|m| m.0).unwrap_or_default(),
            },
            v0728::EmbeddedResourceResource::BlobResourceContents(b) => ResourceContents::Blob {
                uri: b.uri,
                mime_type: b.mime_type,
                blob: b.blob,
                meta: b.meta.map(|m| m.0).unwrap_or_default(),
            },
        }
    }
}

impl From<v0728::ReadResourceResultContentsItem> for ResourceContents {
    fn from(c: v0728::ReadResourceResultContentsItem) -> Self {
        match c {
            v0728::ReadResourceResultContentsItem::TextResourceContents(t) => {
                ResourceContents::Text {
                    uri: t.uri,
                    mime_type: t.mime_type,
                    text: t.text,
                    meta: t.meta.map(|m| m.0).unwrap_or_default(),
                }
            }
            v0728::ReadResourceResultContentsItem::BlobResourceContents(b) => {
                ResourceContents::Blob {
                    uri: b.uri,
                    mime_type: b.mime_type,
                    blob: b.blob,
                    meta: b.meta.map(|m| m.0).unwrap_or_default(),
                }
            }
        }
    }
}

impl From<v0728::ListResourcesResult> for ListResourcesResult {
    fn from(r: v0728::ListResourcesResult) -> Self {
        ListResourcesResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            resources: r.resources.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: Some(CachePolicy::from_wire(
                r.ttl_ms,
                match r.cache_scope {
                    v0728::ListResourcesResultCacheScope::Public => CacheScope::Public,
                    v0728::ListResourcesResultCacheScope::Private => CacheScope::Private,
                },
            )),
        }
    }
}

impl From<v0728::ReadResourceResult> for ReadResourceResult {
    fn from(r: v0728::ReadResourceResult) -> Self {
        ReadResourceResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            contents: r.contents.into_iter().map(Into::into).collect(),
            cache: Some(CachePolicy::from_wire(
                r.ttl_ms,
                match r.cache_scope {
                    v0728::ReadResourceResultCacheScope::Public => CacheScope::Public,
                    v0728::ReadResourceResultCacheScope::Private => CacheScope::Private,
                },
            )),
        }
    }
}

impl From<v0728::ResourceTemplate> for ResourceTemplate {
    fn from(t: v0728::ResourceTemplate) -> Self {
        ResourceTemplate {
            extra: t.extra,
            uri_template: t.uri_template,
            name: t.name,
            title: t.title,
            description: t.description,
            mime_type: t.mime_type,
            annotations: t.annotations.map(Into::into),
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: t.meta.map(|m| m.0).unwrap_or_default(),
        }
    }
}

impl From<v0728::ListResourceTemplatesResult> for ListResourceTemplatesResult {
    fn from(r: v0728::ListResourceTemplatesResult) -> Self {
        ListResourceTemplatesResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            resource_templates: r.resource_templates.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: Some(CachePolicy::from_wire(
                r.ttl_ms,
                match r.cache_scope {
                    v0728::ListResourceTemplatesResultCacheScope::Public => CacheScope::Public,
                    v0728::ListResourceTemplatesResultCacheScope::Private => CacheScope::Private,
                },
            )),
        }
    }
}

impl From<v0728::Role> for Role {
    fn from(r: v0728::Role) -> Self {
        match r {
            v0728::Role::User => Role::User,
            v0728::Role::Assistant => Role::Assistant,
        }
    }
}

impl From<v0728::PromptArgument> for PromptArgument {
    fn from(a: v0728::PromptArgument) -> Self {
        PromptArgument {
            name: a.name,
            title: a.title,
            description: a.description,
            required: a.required.unwrap_or(false),
        }
    }
}

impl From<v0728::Prompt> for Prompt {
    fn from(p: v0728::Prompt) -> Self {
        Prompt {
            extra: p.extra,
            name: p.name,
            title: p.title,
            description: p.description,
            arguments: p.arguments.into_iter().map(Into::into).collect(),
            icons: p.icons.into_iter().map(Into::into).collect(),
            meta: p.meta.map(|m| m.0).unwrap_or_default(),
        }
    }
}

impl From<v0728::PromptMessage> for PromptMessage {
    fn from(m: v0728::PromptMessage) -> Self {
        PromptMessage {
            role: m.role.into(),
            content: m.content.into(),
        }
    }
}

impl From<v0728::ListPromptsResult> for ListPromptsResult {
    fn from(r: v0728::ListPromptsResult) -> Self {
        ListPromptsResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            prompts: r.prompts.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: Some(CachePolicy::from_wire(
                r.ttl_ms,
                match r.cache_scope {
                    v0728::ListPromptsResultCacheScope::Public => CacheScope::Public,
                    v0728::ListPromptsResultCacheScope::Private => CacheScope::Private,
                },
            )),
        }
    }
}

impl From<v0728::GetPromptResult> for GetPromptResult {
    fn from(r: v0728::GetPromptResult) -> Self {
        GetPromptResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            description: r.description,
            messages: r.messages.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<v0728::CompleteResult> for CompleteResult {
    fn from(r: v0728::CompleteResult) -> Self {
        CompleteResult {
            extra: r.extra,
            meta: incoming_meta(r.meta),
            values: r.completion.values,
            total: r
                .completion
                .total
                .and_then(|t| (t >= 0).then(|| u32::try_from(t).unwrap_or(u32::MAX))),
            has_more: r.completion.has_more,
        }
    }
}

// ---- 2025-11-25 wire → neutral ------------------------------------------------

impl From<legacy::ContentBlock> for Content {
    fn from(c: legacy::ContentBlock) -> Self {
        match c {
            legacy::ContentBlock::TextContent(t) => Content::Text {
                text: t.text,
                annotations: t.annotations.map(Into::into),
                meta: t.meta,
            },
            legacy::ContentBlock::ImageContent(i) => Content::Image {
                data: i.data,
                mime_type: i.mime_type,
                annotations: i.annotations.map(Into::into),
                meta: i.meta,
            },
            legacy::ContentBlock::AudioContent(a) => Content::Audio {
                data: a.data,
                mime_type: a.mime_type,
                annotations: a.annotations.map(Into::into),
                meta: a.meta,
            },
            legacy::ContentBlock::EmbeddedResource(e) => Content::Resource {
                contents: e.resource.into(),
                annotations: e.annotations.map(Into::into),
                meta: e.meta,
            },
            legacy::ContentBlock::ResourceLink(l) => Content::ResourceLink(Box::new(l.into())),
        }
    }
}

impl From<legacy::Tool> for Tool {
    fn from(t: legacy::Tool) -> Self {
        Tool {
            extra: t.extra,
            name: t.name,
            title: t.title,
            description: t.description,
            input_schema: legacy_input_schema_to_value(t.input_schema),
            output_schema: t.output_schema.map(legacy_output_schema_to_value),
            task_support: t.execution.and_then(|e| e.task_support).map(Into::into),
            deferred_task: false,
            annotations: t.annotations.map(Into::into),
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: t.meta,
        }
    }
}

impl From<legacy::ToolAnnotations> for ToolAnnotations {
    fn from(a: legacy::ToolAnnotations) -> Self {
        ToolAnnotations {
            title: a.title,
            read_only_hint: a.read_only_hint,
            destructive_hint: a.destructive_hint,
            idempotent_hint: a.idempotent_hint,
            open_world_hint: a.open_world_hint,
        }
    }
}

impl From<legacy::Icon> for Icon {
    fn from(i: legacy::Icon) -> Self {
        let mut icon = Icon::new(i.src).with_sizes(i.sizes);
        icon.mime_type = i.mime_type;
        icon.theme = i.theme.map(|t| match t {
            legacy::IconTheme::Light => IconTheme::Light,
            legacy::IconTheme::Dark => IconTheme::Dark,
        });
        icon
    }
}

impl From<legacy::ListToolsResult> for ListToolsResult {
    fn from(r: legacy::ListToolsResult) -> Self {
        ListToolsResult {
            extra: r.extra,
            meta: r.meta,
            tools: r.tools.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            // The 2025-11-25 wire has no cache fields (SEP-2549 is draft-only).
            cache: None,
        }
    }
}

impl From<legacy::CallToolResult> for CallToolResult {
    fn from(r: legacy::CallToolResult) -> Self {
        CallToolResult {
            extra: r.extra,
            meta: r.meta,
            content: r.content.into_iter().map(Into::into).collect(),
            is_error: r.is_error.unwrap_or(false),
            structured_content: r.structured_content.map(|o| Value::Object(o.0)),
        }
    }
}

impl From<legacy::Resource> for Resource {
    fn from(r: legacy::Resource) -> Self {
        Resource {
            extra: r.extra,
            uri: r.uri,
            name: r.name,
            title: r.title,
            description: r.description,
            mime_type: r.mime_type,
            // A negative size is no size at all, not a zero-byte resource.
            size: r.size.and_then(|s| u64::try_from(s).ok()),
            annotations: r.annotations.map(Into::into),
            icons: r.icons.into_iter().map(Into::into).collect(),
            meta: r.meta,
        }
    }
}

impl From<legacy::Annotations> for Annotations {
    fn from(a: legacy::Annotations) -> Self {
        Annotations {
            audience: a.audience.into_iter().map(Into::into).collect(),
            priority: a.priority,
            last_modified: a.last_modified,
        }
    }
}

impl From<legacy::ResourceLink> for Resource {
    fn from(l: legacy::ResourceLink) -> Self {
        Resource {
            extra: Map::new(),
            uri: l.uri,
            name: l.name,
            title: l.title,
            description: l.description,
            mime_type: l.mime_type,
            size: l.size.and_then(|s| u64::try_from(s).ok()),
            annotations: l.annotations.map(Into::into),
            icons: l.icons.into_iter().map(Into::into).collect(),
            meta: l.meta,
        }
    }
}

impl From<legacy::EmbeddedResourceResource> for ResourceContents {
    fn from(r: legacy::EmbeddedResourceResource) -> Self {
        match r {
            legacy::EmbeddedResourceResource::TextResourceContents(t) => ResourceContents::Text {
                uri: t.uri,
                mime_type: t.mime_type,
                text: t.text,
                meta: t.meta,
            },
            legacy::EmbeddedResourceResource::BlobResourceContents(b) => ResourceContents::Blob {
                uri: b.uri,
                mime_type: b.mime_type,
                blob: b.blob,
                meta: b.meta,
            },
        }
    }
}

impl From<legacy::ReadResourceResultContentsItem> for ResourceContents {
    fn from(c: legacy::ReadResourceResultContentsItem) -> Self {
        match c {
            legacy::ReadResourceResultContentsItem::TextResourceContents(t) => {
                ResourceContents::Text {
                    uri: t.uri,
                    mime_type: t.mime_type,
                    text: t.text,
                    meta: t.meta,
                }
            }
            legacy::ReadResourceResultContentsItem::BlobResourceContents(b) => {
                ResourceContents::Blob {
                    uri: b.uri,
                    mime_type: b.mime_type,
                    blob: b.blob,
                    meta: b.meta,
                }
            }
        }
    }
}

impl From<legacy::ListResourcesResult> for ListResourcesResult {
    fn from(r: legacy::ListResourcesResult) -> Self {
        ListResourcesResult {
            extra: r.extra,
            meta: r.meta,
            resources: r.resources.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: None,
        }
    }
}

impl From<legacy::ReadResourceResult> for ReadResourceResult {
    fn from(r: legacy::ReadResourceResult) -> Self {
        ReadResourceResult {
            extra: r.extra,
            meta: r.meta,
            contents: r.contents.into_iter().map(Into::into).collect(),
            cache: None,
        }
    }
}

impl From<legacy::ResourceTemplate> for ResourceTemplate {
    fn from(t: legacy::ResourceTemplate) -> Self {
        ResourceTemplate {
            extra: t.extra,
            uri_template: t.uri_template,
            name: t.name,
            title: t.title,
            description: t.description,
            mime_type: t.mime_type,
            annotations: t.annotations.map(Into::into),
            icons: t.icons.into_iter().map(Into::into).collect(),
            meta: t.meta,
        }
    }
}

impl From<legacy::ListResourceTemplatesResult> for ListResourceTemplatesResult {
    fn from(r: legacy::ListResourceTemplatesResult) -> Self {
        ListResourceTemplatesResult {
            extra: r.extra,
            meta: r.meta,
            resource_templates: r.resource_templates.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: None,
        }
    }
}

impl From<legacy::Role> for Role {
    fn from(r: legacy::Role) -> Self {
        match r {
            legacy::Role::User => Role::User,
            legacy::Role::Assistant => Role::Assistant,
        }
    }
}

impl From<legacy::PromptArgument> for PromptArgument {
    fn from(a: legacy::PromptArgument) -> Self {
        PromptArgument {
            name: a.name,
            title: a.title,
            description: a.description,
            required: a.required.unwrap_or(false),
        }
    }
}

impl From<legacy::Prompt> for Prompt {
    fn from(p: legacy::Prompt) -> Self {
        Prompt {
            extra: p.extra,
            name: p.name,
            title: p.title,
            description: p.description,
            arguments: p.arguments.into_iter().map(Into::into).collect(),
            icons: p.icons.into_iter().map(Into::into).collect(),
            meta: p.meta,
        }
    }
}

impl From<legacy::PromptMessage> for PromptMessage {
    fn from(m: legacy::PromptMessage) -> Self {
        PromptMessage {
            role: m.role.into(),
            content: m.content.into(),
        }
    }
}

impl From<legacy::ListPromptsResult> for ListPromptsResult {
    fn from(r: legacy::ListPromptsResult) -> Self {
        ListPromptsResult {
            extra: r.extra,
            meta: r.meta,
            prompts: r.prompts.into_iter().map(Into::into).collect(),
            next_cursor: r.next_cursor,
            cache: None,
        }
    }
}

impl From<legacy::GetPromptResult> for GetPromptResult {
    fn from(r: legacy::GetPromptResult) -> Self {
        GetPromptResult {
            extra: r.extra,
            meta: r.meta,
            description: r.description,
            messages: r.messages.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<legacy::CompleteResult> for CompleteResult {
    fn from(r: legacy::CompleteResult) -> Self {
        CompleteResult {
            extra: r.extra,
            meta: r.meta,
            values: r.completion.values,
            total: r
                .completion
                .total
                .and_then(|t| (t >= 0).then(|| u32::try_from(t).unwrap_or(u32::MAX))),
            has_more: r.completion.has_more,
        }
    }
}

// ---- 2025-06-18 ----------------------------------------------------------------
//
// `2025-06-18` is `2025-11-25` minus a closed list of additions, so its
// conversions are a step down from the `legacy` ones rather than a third
// hand-written set — see [`crate::v2025_06_18::convert`] for why, and for the
// per-type detail of what each step drops. These are only the entry points the
// dispatcher and client name; everything they touch is converted there.

/// Both directions of the neutral bridge for one result type, routed through
/// the `2025-11-25` wire.
macro_rules! neutral_via_legacy {
    ($($ty:ident),+ $(,)?) => {$(
        impl From<$ty> for v06::$ty {
            fn from(n: $ty) -> Self {
                legacy::$ty::from(n).into()
            }
        }

        impl From<v06::$ty> for $ty {
            fn from(w: v06::$ty) -> Self {
                legacy::$ty::from(w).into()
            }
        }
    )+};
}

neutral_via_legacy!(
    // Results — the dispatch surface.
    ListToolsResult,
    CallToolResult,
    ListResourcesResult,
    ListResourceTemplatesResult,
    ReadResourceResult,
    ListPromptsResult,
    GetPromptResult,
    CompleteResult,
    // Elements, matching what the `2025-11-25` family exposes.
    Tool,
    ToolAnnotations,
    Resource,
    ResourceTemplate,
    Prompt,
    PromptArgument,
    PromptMessage,
    Annotations,
    Role,
);
