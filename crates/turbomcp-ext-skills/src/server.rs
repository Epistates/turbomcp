//! The server half of the Skills extension.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use turbomcp_core::{JsonRpcMessage, JsonRpcResponse, McpError, RequestContext};
use turbomcp_protocol::neutral;
use turbomcp_protocol::v2026_07_28::types as v0728;
use turbomcp_server::{Extension, ExtensionRequest};

use crate::catalog::{CatalogFile, DirectoryEntry, SkillCatalog, is_text_mime};
use crate::wire::{
    CacheScope, EXTENSION_ID, GetSkillResult, ListSkillsResult, RESOURCES_DIRECTORY_READ,
    RESULT_TYPE_COMPLETE, ReadResourceDirectoryResult, SKILLS_GET, SKILLS_LIST,
};

const METHODS: &[&str] = &[SKILLS_LIST, SKILLS_GET];
const METHODS_WITH_DIRECTORY: &[&str] = &[SKILLS_LIST, SKILLS_GET, RESOURCES_DIRECTORY_READ];

/// Serves a [`SkillCatalog`] as `io.modelcontextprotocol/skills`.
///
/// The extension owns `skills/list` and `skills/get`, contributes the core
/// `resources` capability, and answers `resources/read` for every file in the
/// catalog, including files omitted from `resources/list`.
#[derive(Clone)]
pub struct SkillsExtension {
    catalog: Arc<SkillCatalog>,
    directory_read: bool,
    page_size: usize,
    ttl_ms: u64,
    cache_scope: CacheScope,
}

impl core::fmt::Debug for SkillsExtension {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SkillsExtension")
            .field("skills", &self.catalog.skills().len())
            .field("directory_read", &self.directory_read)
            .field("page_size", &self.page_size)
            .finish_non_exhaustive()
    }
}

impl SkillsExtension {
    /// Serve `catalog` with the required methods and no optional directory
    /// reads.
    #[must_use]
    pub fn new(catalog: SkillCatalog) -> Self {
        Self {
            catalog: Arc::new(catalog),
            directory_read: false,
            page_size: 50,
            ttl_ms: 300_000,
            cache_scope: CacheScope::Public,
        }
    }

    /// Enable or disable `resources/directory/read`. Enabling it also
    /// advertises `directoryRead: true`.
    #[must_use]
    pub fn with_directory_read(mut self, enabled: bool) -> Self {
        self.directory_read = enabled;
        self
    }

    /// Maximum entries per `skills/list` or directory page (default 50).
    ///
    /// # Panics
    /// If `page_size` is zero.
    #[must_use]
    pub fn with_page_size(mut self, page_size: usize) -> Self {
        assert!(
            page_size > 0,
            "a skills page must contain at least one entry"
        );
        self.page_size = page_size;
        self
    }

    /// Freshness hint for list/get/directory results.
    #[must_use]
    pub fn with_cache(mut self, ttl_ms: u64, scope: CacheScope) -> Self {
        self.ttl_ms = ttl_ms;
        self.cache_scope = scope;
        self
    }

    fn list(&self, params: ListSkillsParams) -> Result<Value, McpError> {
        let skills = self.catalog.skills();
        let start = decode_cursor(params.cursor.as_deref(), skills.len())?;
        let end = start.saturating_add(self.page_size).min(skills.len());
        let result = ListSkillsResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            skills: skills[start..end].to_vec(),
            next_cursor: next_cursor(end, skills.len()),
            ttl_ms: self.ttl_ms,
            cache_scope: self.cache_scope,
        };
        to_value(result)
    }

    fn get(&self, params: GetSkillParams) -> Result<Value, McpError> {
        let skill = self.catalog.get(&params.uri).ok_or_else(|| {
            McpError::invalid_params(format!("No skill is served at {}", params.uri))
        })?;
        to_value(GetSkillResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            skill: skill.clone(),
            ttl_ms: self.ttl_ms,
            cache_scope: self.cache_scope,
        })
    }

    fn read_directory(&self, params: ReadDirectoryParams) -> Result<Value, McpError> {
        let entries = self.catalog.read_directory(&params.uri).ok_or_else(|| {
            McpError::invalid_params(format!(
                "{} does not exist or is not a directory resource",
                params.uri
            ))
        })?;
        let start = decode_cursor(params.cursor.as_deref(), entries.len())?;
        let end = start.saturating_add(self.page_size).min(entries.len());
        let resources = entries[start..end].iter().map(directory_resource).collect();
        to_value(ReadResourceDirectoryResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            resources,
            next_cursor: next_cursor(end, entries.len()),
            ttl_ms: self.ttl_ms,
            cache_scope: self.cache_scope,
        })
    }
}

#[async_trait]
impl Extension for SkillsExtension {
    fn id(&self) -> &'static str {
        EXTENSION_ID
    }

    fn settings(&self) -> Value {
        if self.directory_read {
            serde_json::json!({ "directoryRead": true })
        } else {
            Value::Object(Map::new())
        }
    }

    fn methods(&self) -> &'static [&'static str] {
        if self.directory_read {
            METHODS_WITH_DIRECTORY
        } else {
            METHODS
        }
    }

    fn contributes_resources(&self) -> bool {
        true
    }

    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        let id = request.request.id.clone();
        let version = request.context.protocol_version.clone();
        let method = request.request.method.as_str();
        let result = match method {
            SKILLS_LIST => {
                parse_opt(request.request.params.as_ref()).and_then(|params| self.list(params))
            }
            SKILLS_GET => {
                parse_opt(request.request.params.as_ref()).and_then(|params| self.get(params))
            }
            RESOURCES_DIRECTORY_READ if self.directory_read => {
                parse_opt(request.request.params.as_ref())
                    .and_then(|params| self.read_directory(params))
            }
            _ => Err(McpError::method_not_found(method)),
        };
        match result {
            Ok(value) => JsonRpcResponse::success(id, value).into(),
            Err(error) => JsonRpcResponse::error(id, error.to_jsonrpc_error(&version)).into(),
        }
    }

    async fn read_resource(
        &self,
        uri: &str,
        _context: &RequestContext,
    ) -> Option<Result<neutral::ReadResourceResult, McpError>> {
        if let Some(file) = self.catalog.file(uri) {
            return Some(Ok(neutral::ReadResourceResult::new(vec![contents(file)])));
        }
        if self.catalog.contains_directory(uri) {
            return Some(Err(McpError::invalid_params(format!(
                "{uri} is a directory resource; use {RESOURCES_DIRECTORY_READ}"
            ))));
        }
        // The extension owns the `skill:` scheme (case-insensitively per
        // RFC 3986): an unknown URI there is a protocol error, not a reason to
        // fall through to an unrelated core resource.
        if uri.len() >= 6 && uri.as_bytes()[..6].eq_ignore_ascii_case(b"skill:") {
            return Some(Err(McpError::invalid_params(format!(
                "No skill file is served at {uri}"
            ))));
        }
        None
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListSkillsParams {
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GetSkillParams {
    uri: String,
}

#[derive(Debug, Deserialize)]
struct ReadDirectoryParams {
    uri: String,
    cursor: Option<String>,
}

fn parse_opt<T: DeserializeOwned>(params: Option<&Value>) -> Result<T, McpError> {
    match params {
        Some(value) => T::deserialize(value),
        None => serde_json::from_value(Value::Object(Map::new())),
    }
    .map_err(|e| McpError::invalid_params(format!("invalid extension params: {e}")))
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, McpError> {
    serde_json::to_value(value).map_err(|e| McpError::internal(format!("serialize result: {e}")))
}

fn decode_cursor(cursor: Option<&str>, len: usize) -> Result<usize, McpError> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    let offset = cursor
        .strip_prefix("v1:")
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|offset| *offset <= len)
        .ok_or_else(|| McpError::invalid_params(format!("invalid cursor: {cursor}")))?;
    Ok(offset)
}

fn next_cursor(end: usize, len: usize) -> Option<String> {
    (end < len).then(|| format!("v1:{end}"))
}

fn contents(file: &CatalogFile) -> neutral::ResourceContents {
    let mime = file.mime_type.clone();
    if is_text_mime(&mime)
        && let Ok(text) = std::str::from_utf8(&file.bytes)
    {
        return neutral::ResourceContents::text(file.uri.clone(), text).with_mime_type(mime);
    }
    neutral::ResourceContents::blob(
        file.uri.clone(),
        base64::engine::general_purpose::STANDARD.encode(&file.bytes),
    )
    .with_mime_type(mime)
}

fn directory_resource(entry: &DirectoryEntry) -> v0728::Resource {
    let mut resource = neutral::Resource::new(entry.uri.clone(), entry.name.clone())
        .with_mime_type(entry.mime_type.clone());
    if let Some(size) = entry.size {
        resource = resource.with_size(size);
    }
    v0728::Resource::from(resource)
}
