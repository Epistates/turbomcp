//! Version-stable, handler-facing types — the surface user handlers speak.
//!
//! Handlers must not couple to a wire version. They return these neutral types;
//! the `VersionDispatcher` widens them to the *active* version's generated wire
//! type, filling version-specific required fields (`resultType`, `cacheScope`,
//! `ttlMs`, …) with spec defaults the handler shouldn't have to know about.
//!
//! This is a deliberately hand-curated surface, distinct from the full
//! per-version generated one. Because the trait signatures in
//! `turbomcp-server` are expressed in these types, a new wire revision adds
//! conversions here without changing any handler.
//!
//! Conversions go both ways. Neutral to wire is total (`From`, never
//! failing), so a handler's result can always be serialized; wire to neutral
//! is the client's inbound path, narrowing a decoded result to these types.
//! [`WireType`] wraps both for one chosen revision.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use serde_json::{Map, Value};
use turbomcp_core::{McpError, ProtocolVersion};

use crate::v2025_06_18::types as v06;
use crate::v2025_11_25::types as legacy;
use crate::v2026_07_28::types as v0728;

/// SemVer-stable wire serialization for version-neutral MCP types.
///
/// Standalone consumers of `turbomcp-protocol` convert any neutral type to or
/// from its JSON wire representation for a chosen [`ProtocolVersion`] without
/// importing the internal per-revision wire modules. Only the revisions in
/// [`ProtocolVersion::SUPPORTED`] have a wire form here; any other version is
/// an error, never a payload shaped for a revision the peer didn't agree to.
pub trait WireType: Sized {
    /// Render this neutral value to its JSON wire form for `version`,
    /// consuming it: the per-revision conversions take the value by move, so
    /// a caller holding a reference clones only when it must.
    ///
    /// # Errors
    /// [`McpErrorKind::UnsupportedProtocolVersion`](turbomcp_core::McpErrorKind::UnsupportedProtocolVersion) for a version outside
    /// [`ProtocolVersion::SUPPORTED`], or [`McpErrorKind::Internal`](turbomcp_core::McpErrorKind::Internal) if
    /// serialization fails.
    fn into_wire_value(self, version: &ProtocolVersion) -> Result<Value, McpError>;

    /// Parse a neutral value from its JSON wire form for `version`.
    ///
    /// # Errors
    /// [`McpErrorKind::UnsupportedProtocolVersion`](turbomcp_core::McpErrorKind::UnsupportedProtocolVersion) for a version outside
    /// [`ProtocolVersion::SUPPORTED`], or [`McpErrorKind::InvalidParams`](turbomcp_core::McpErrorKind::InvalidParams) if
    /// `value` does not match `version`'s schema.
    fn from_wire_value(version: &ProtocolVersion, value: Value) -> Result<Self, McpError>;
}

/// The error for a version [`WireType`] has no wire form for.
fn no_wire_form(version: &ProtocolVersion) -> McpError {
    McpError::unsupported_protocol_version(
        Some(version.as_str()),
        ProtocolVersion::SUPPORTED
            .iter()
            .map(|v| v.as_str().to_string())
            .collect(),
    )
}

macro_rules! impl_wire_type {
    ($neutral:ty, $wire:ident) => {
        impl WireType for $neutral {
            fn into_wire_value(self, version: &ProtocolVersion) -> Result<Value, McpError> {
                match version {
                    ProtocolVersion::V2025_06_18 => {
                        serde_json::to_value(v06::$wire::from(self)).map_err(Into::into)
                    }
                    ProtocolVersion::V2025_11_25 => {
                        serde_json::to_value(legacy::$wire::from(self)).map_err(Into::into)
                    }
                    ProtocolVersion::V2026_07_28 => {
                        serde_json::to_value(v0728::$wire::from(self)).map_err(Into::into)
                    }
                    other => Err(no_wire_form(other)),
                }
            }

            fn from_wire_value(version: &ProtocolVersion, value: Value) -> Result<Self, McpError> {
                let invalid = |e: serde_json::Error| McpError::invalid_params(e.to_string());
                match version {
                    ProtocolVersion::V2025_06_18 => serde_json::from_value::<v06::$wire>(value)
                        .map(Self::from)
                        .map_err(invalid),
                    ProtocolVersion::V2025_11_25 => serde_json::from_value::<legacy::$wire>(value)
                        .map(Self::from)
                        .map_err(invalid),
                    ProtocolVersion::V2026_07_28 => serde_json::from_value::<v0728::$wire>(value)
                        .map(Self::from)
                        .map_err(invalid),
                    other => Err(no_wire_form(other)),
                }
            }
        }
    };
}

impl_wire_type!(Tool, Tool);
impl_wire_type!(ListToolsResult, ListToolsResult);
impl_wire_type!(CallToolResult, CallToolResult);
impl_wire_type!(Resource, Resource);
impl_wire_type!(ResourceTemplate, ResourceTemplate);
impl_wire_type!(ListResourcesResult, ListResourcesResult);
impl_wire_type!(ListResourceTemplatesResult, ListResourceTemplatesResult);
impl_wire_type!(ReadResourceResult, ReadResourceResult);
impl_wire_type!(Prompt, Prompt);
impl_wire_type!(ListPromptsResult, ListPromptsResult);
impl_wire_type!(GetPromptResult, GetPromptResult);
impl_wire_type!(CompleteResult, CompleteResult);
impl From<Content> for v06::ContentBlock {
    fn from(c: Content) -> Self {
        legacy::ContentBlock::from(c).into()
    }
}

impl From<v06::ContentBlock> for Content {
    fn from(c: v06::ContentBlock) -> Self {
        legacy::ContentBlock::from(c).into()
    }
}

impl_wire_type!(Content, ContentBlock);

/// The keys each revision declares for the generated type `$ty`: one
/// revision's list (`declared!(Root, version)`), or all three for a value
/// whose revision isn't known (`declared!(Root)`) or isn't one this build
/// speaks, where an extra is written only if no revision declares its key.
macro_rules! declared {
    ($ty:ident, $version:expr) => {{
        let declared: &[&[&str]] = match $version {
            ProtocolVersion::V2026_07_28 => &[v0728::$ty::DECLARED],
            ProtocolVersion::V2025_11_25 => &[legacy::$ty::DECLARED],
            ProtocolVersion::V2025_06_18 => &[v06::$ty::DECLARED],
            _ => declared!($ty),
        };
        declared
    }};
    ($ty:ident) => {
        &[
            v0728::$ty::DECLARED,
            legacy::$ty::DECLARED,
            v06::$ty::DECLARED,
        ]
    };
}

/// Write `extra` into a hand-built wire object: only the keys no list in
/// `declared` names and `out` doesn't already hold, so an extra can't shadow
/// a field.
fn write_extra(out: &mut Map<String, Value>, extra: &Map<String, Value>, declared: &[&[&str]]) {
    for (key, value) in extra {
        if key != "_meta"
            && !declared.iter().any(|d| d.contains(&key.as_str()))
            && !out.contains_key(key)
        {
            out.insert(key.clone(), value.clone());
        }
    }
}

/// The keys of a wire object that no revision declares.
fn read_extra(obj: &Map<String, Value>, declared: &[&[&str]]) -> Map<String, Value> {
    obj.iter()
        .filter(|(key, _)| !declared.iter().any(|d| d.contains(&key.as_str())))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Canonical `2026-07-28` `resultType` wire strings.
///
/// The `2026-07-28` schema made `ResultType` an open string (SEP-2322: extensible
/// result types); these are the two values the spec defines. Clients MUST
/// treat an absent field as `"complete"`.
pub mod result_type {
    /// The request completed; the result carries the final content.
    pub const COMPLETE: &str = "complete";
    /// The request needs more input; the result is an `InputRequiredResult`.
    pub const INPUT_REQUIRED: &str = "input_required";
}

/// A neutral content block. The enum is `#[non_exhaustive]` so further block
/// kinds (embedded resources, resource links) slot in without breaking callers,
/// and each variant is `#[non_exhaustive]` so future per-block spec fields slot
/// in too — construct via [`Content::text`] & co. and match with `..`.
/// (`PartialEq` only: block annotations carry an `f64` priority.)
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Content {
    /// Plain UTF-8 text.
    #[non_exhaustive]
    Text {
        /// The text.
        text: String,
        /// Display annotations for this block (audience/priority/lastModified).
        annotations: Option<Annotations>,
        /// Arbitrary `_meta` for this block (namespaced keys per the spec's
        /// `_meta` conventions). Empty = absent on the wire.
        meta: Map<String, Value>,
    },
    /// Base64-encoded image data with its MIME type (e.g. `image/png`).
    #[non_exhaustive]
    Image {
        /// Base64-encoded image bytes.
        data: String,
        /// The image MIME type.
        mime_type: String,
        /// Display annotations for this block (audience/priority/lastModified).
        annotations: Option<Annotations>,
        /// Arbitrary `_meta` for this block. Empty = absent on the wire.
        meta: Map<String, Value>,
    },
    /// Base64-encoded audio data with its MIME type (e.g. `audio/wav`).
    #[non_exhaustive]
    Audio {
        /// Base64-encoded audio bytes.
        data: String,
        /// The audio MIME type.
        mime_type: String,
        /// Display annotations for this block (audience/priority/lastModified).
        annotations: Option<Annotations>,
        /// Arbitrary `_meta` for this block. Empty = absent on the wire.
        meta: Map<String, Value>,
    },
    /// An embedded resource: the resource's contents inline (text or a base64
    /// blob), carried in a message rather than referenced by URI. The block
    /// carries its own annotations/`_meta`, distinct from the contents'
    /// [`ResourceContents`] `_meta`.
    #[non_exhaustive]
    Resource {
        /// The embedded resource contents.
        contents: ResourceContents,
        /// Display annotations for this block (audience/priority/lastModified).
        annotations: Option<Annotations>,
        /// Arbitrary `_meta` for this block. Empty = absent on the wire.
        meta: Map<String, Value>,
    },
    /// A link to a resource by URI + descriptor (name/title/MIME/size), without
    /// its contents — the client can `resources/read` it. Boxed: a full
    /// [`Resource`] (annotations/icons/`_meta`) would otherwise dominate the
    /// enum's size, taxing every text block in a content vector. The wire
    /// block's annotations/`_meta` are the resource's own fields.
    ResourceLink(Box<Resource>),
}

impl Content {
    /// A text content block.
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text {
            text: s.into(),
            annotations: None,
            meta: Map::new(),
        }
    }

    /// An image content block from base64 data and a MIME type.
    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Image {
            data: data.into(),
            mime_type: mime_type.into(),
            annotations: None,
            meta: Map::new(),
        }
    }

    /// An audio content block from base64 data and a MIME type.
    pub fn audio(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self::Audio {
            data: data.into(),
            mime_type: mime_type.into(),
            annotations: None,
            meta: Map::new(),
        }
    }

    /// An embedded-resource content block carrying the resource contents inline.
    pub fn resource(contents: ResourceContents) -> Self {
        Self::Resource {
            contents,
            annotations: None,
            meta: Map::new(),
        }
    }

    /// A resource-link content block referencing a resource by URI.
    pub fn resource_link(resource: Resource) -> Self {
        Self::ResourceLink(Box::new(resource))
    }

    /// Set this block's display annotations (builder style). On a resource
    /// link, sets the linked resource's annotations — on the wire they are the
    /// same fields.
    #[must_use]
    pub fn with_annotations(mut self, a: Annotations) -> Self {
        match &mut self {
            Self::Text { annotations, .. }
            | Self::Image { annotations, .. }
            | Self::Audio { annotations, .. }
            | Self::Resource { annotations, .. } => *annotations = Some(a),
            Self::ResourceLink(r) => r.annotations = Some(a),
        }
        self
    }

    /// Add one `_meta` entry to this block (builder style). On a resource
    /// link, adds to the linked resource's `_meta` — on the wire they are the
    /// same field.
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        match &mut self {
            Self::Text { meta, .. }
            | Self::Image { meta, .. }
            | Self::Audio { meta, .. }
            | Self::Resource { meta, .. } => {
                meta.insert(key.into(), value);
            }
            Self::ResourceLink(r) => {
                r.meta.insert(key.into(), value);
            }
        }
        self
    }
}

/// Whether a tool supports being run as an asynchronous task (`2025-11-25` core
/// Tasks). Mirrors the wire `execution.taskSupport`; the draft models Tasks as a
/// server-directed extension instead, so this rides only the legacy wire, and
/// on `2026-07-28` it tells the Tasks extension which tools to taskify.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskSupport {
    /// The tool must not be run as a task.
    Forbidden,
    /// The tool may be run as a task at the client's request.
    Optional,
    /// The tool is always run as a task.
    Required,
}

/// Where a task is in its life. `2025-11-25` core Tasks and the `2026-07-28`
/// Tasks extension share these states and their wire strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskStatus {
    /// Running.
    Working,
    /// Waiting on input from the requestor.
    InputRequired,
    /// Finished successfully.
    Completed,
    /// Finished with a failure.
    Failed,
    /// Cancelled before it finished.
    Cancelled,
}

impl TaskStatus {
    /// Whether the task has finished (completed, failed or cancelled) and
    /// will not change again.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// The wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::InputRequired => "input_required",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse a wire string; unknown values are `None`.
    #[must_use]
    pub fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "working" => Self::Working,
            "input_required" => Self::InputRequired,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }
}

impl From<TaskStatus> for legacy::TaskStatus {
    fn from(s: TaskStatus) -> Self {
        match s {
            TaskStatus::Working => Self::Working,
            TaskStatus::InputRequired => Self::InputRequired,
            TaskStatus::Completed => Self::Completed,
            TaskStatus::Failed => Self::Failed,
            TaskStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<legacy::TaskStatus> for TaskStatus {
    fn from(s: legacy::TaskStatus) -> Self {
        match s {
            legacy::TaskStatus::Working => Self::Working,
            legacy::TaskStatus::InputRequired => Self::InputRequired,
            legacy::TaskStatus::Completed => Self::Completed,
            legacy::TaskStatus::Failed => Self::Failed,
            legacy::TaskStatus::Cancelled => Self::Cancelled,
        }
    }
}

// ---- progress -----------------------------------------------------------------

/// One `notifications/progress` update, as a requester sees it: how far along,
/// out of how much if known, and what is happening. The same on every
/// revision.
///
/// "The `progress` value MUST increase with each notification, even if the
/// total is unknown", so a consumer can treat them as a running figure.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Progress {
    /// Progress so far.
    pub progress: f64,
    /// The total, if the sender knows it.
    pub total: Option<f64>,
    /// A human-readable description of the current step.
    pub message: Option<String>,
}

impl Progress {
    /// Read a progress update from `notifications/progress` params. `None` if
    /// they carry no numeric `progress`.
    #[must_use]
    pub fn from_params(params: &Value) -> Option<Self> {
        Some(Self {
            progress: params.get("progress")?.as_f64()?,
            total: params.get("total").and_then(Value::as_f64),
            message: params
                .get("message")
                .and_then(Value::as_str)
                .map(String::from),
        })
    }

    /// `progress / total`, when the total is known and positive.
    #[must_use]
    pub fn fraction(&self) -> Option<f64> {
        self.total.filter(|t| *t > 0.0).map(|t| self.progress / t)
    }
}

/// One `notifications/message` log entry, as a client sees it. The same on
/// every revision.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LogMessage {
    /// Its severity.
    pub level: turbomcp_core::LogLevel,
    /// The logger that emitted it, if named.
    pub logger: Option<String>,
    /// What was logged: any JSON value.
    pub data: Value,
}

impl LogMessage {
    /// Read a log entry from `notifications/message` params. `None` if they
    /// carry no recognized `level`.
    #[must_use]
    pub fn from_params(params: &Value) -> Option<Self> {
        Some(Self {
            level: <turbomcp_core::LogLevel as serde::Deserialize>::deserialize(
                params.get("level")?,
            )
            .ok()?,
            logger: params
                .get("logger")
                .and_then(Value::as_str)
                .map(String::from),
            data: params.get("data").cloned().unwrap_or(Value::Null),
        })
    }
}

// ---- pagination ---------------------------------------------------------------

/// Inbound parameters shared by every `*/list` method: an opaque pagination
/// cursor (absent on the first page). The framework decodes it from the wire;
/// handlers echo a `next_cursor` in their result to advertise another page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListParams {
    /// Cursor returned by a previous page, or `None` for the first page.
    pub cursor: Option<String>,
}

impl ListParams {
    /// First-page request (no cursor).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Request continuing from `cursor`.
    #[must_use]
    pub fn with_cursor(cursor: impl Into<String>) -> Self {
        Self {
            cursor: Some(cursor.into()),
        }
    }

    /// Refuse a cursor on a listing that is always one unbounded page.
    ///
    /// "Invalid cursors **SHOULD** result in an error with code -32602." A
    /// listing that never sets `next_cursor` never issued one, so any cursor
    /// it is handed is invalid by construction — returning the full list
    /// instead makes a client's paging loop look like it worked and quietly
    /// re-reads page one forever.
    ///
    /// `listing` names the method for the error message.
    ///
    /// # Errors
    /// [`McpErrorKind::InvalidParams`](turbomcp_core::McpErrorKind::InvalidParams) when a cursor is present.
    pub fn reject_unknown_cursor(&self, listing: &str) -> Result<(), McpError> {
        match &self.cursor {
            None => Ok(()),
            Some(cursor) => Err(McpError::invalid_params(alloc::format!(
                "unknown cursor `{cursor}`: {listing} returns a single page and \
                 issues no cursor"
            ))),
        }
    }
}

// ---- subscriptions (`subscriptions/listen`, 2026-07-28) ------------------------

/// What a client asks to be notified about on a `subscriptions/listen` stream.
///
/// Draft-only: `2026-07-28` replaced both `resources/subscribe` and the HTTP
/// GET stream with one long-lived subscription carrying this filter. The
/// server intersects it with the capabilities it actually registered and
/// reports the agreed subset in the acknowledgement, so asking for something
/// unsupported narrows the subscription rather than failing it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubscriptionFilter {
    /// Notify on `notifications/tools/list_changed`.
    pub tools_list_changed: bool,
    /// Notify on `notifications/resources/list_changed`.
    pub resources_list_changed: bool,
    /// Notify on `notifications/prompts/list_changed`.
    pub prompts_list_changed: bool,
    /// Notify on `notifications/resources/updated` for these URIs — the
    /// replacement for `2025-11-25`'s `resources/subscribe`.
    pub resource_subscriptions: Vec<String>,
    /// Extension-owned notification filters, merged into the
    /// `subscriptions/listen` request alongside the core flags (for example
    /// `{"eventsListChanged": true}`). The server offers the raw object to
    /// each extension.
    pub extension_notifications: Map<String, Value>,
}

impl SubscriptionFilter {
    /// An empty filter — subscribe to nothing, then opt in.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribe to every `*_list_changed` notification.
    #[must_use]
    pub fn all_list_changed() -> Self {
        Self {
            tools_list_changed: true,
            resources_list_changed: true,
            prompts_list_changed: true,
            resource_subscriptions: Vec::new(),
            extension_notifications: Map::new(),
        }
    }

    /// Also watch `uri` for `notifications/resources/updated`.
    #[must_use]
    pub fn with_resource(mut self, uri: impl Into<String>) -> Self {
        self.resource_subscriptions.push(uri.into());
        self
    }

    /// Ask for an extension-owned notification filter.
    #[must_use]
    pub fn with_extension_notification(mut self, name: impl Into<String>, value: Value) -> Self {
        self.extension_notifications.insert(name.into(), value);
        self
    }
}

// ---- caching (SEP-2549) --------------------------------------------------------

/// Whether shared intermediaries may cache a response (SEP-2549).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CacheScope {
    /// Only the requesting client may cache the response.
    Private,
    /// Shared intermediaries may cache the response.
    Public,
}

/// A freshness declaration for a cacheable result (SEP-2549): `ttl_ms` is the
/// server's freshness hint in milliseconds (`0` = immediately stale — clients
/// should not cache), `scope` controls shared-intermediary caching. Carried on
/// the `2026-07-28` wire (`ttlMs`/`cacheScope`, required on every cacheable
/// result); the `2025-11-25` wire has no cache fields, so the policy is
/// dropped there.
///
/// Servers configure a default per capability via `ServerBuilder::with_cache_policy`
/// (in `turbomcp-server`); a handler-set policy on a result wins over that
/// default. Complements — never replaces — the `*_list_changed` notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct CachePolicy {
    /// Freshness hint in milliseconds; `0` means immediately stale.
    pub ttl_ms: u64,
    /// Who may cache the response.
    pub scope: CacheScope,
}

impl CachePolicy {
    /// Immediately stale + private: the conservative wire default.
    pub const NO_CACHE: CachePolicy = CachePolicy {
        ttl_ms: 0,
        scope: CacheScope::Private,
    };

    /// A private (client-only) cache window of `ttl`.
    #[must_use]
    pub fn private(ttl: core::time::Duration) -> Self {
        Self {
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
            scope: CacheScope::Private,
        }
    }

    /// A public (shared-intermediary) cache window of `ttl`.
    #[must_use]
    pub fn public(ttl: core::time::Duration) -> Self {
        Self {
            ttl_ms: u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
            scope: CacheScope::Public,
        }
    }

    /// Build from the wire fields (`ttlMs` + a decoded [`CacheScope`]).
    #[must_use]
    pub fn from_wire(ttl_ms: u64, scope: CacheScope) -> Self {
        Self { ttl_ms, scope }
    }
}

/// A neutral result that carries a [`CachePolicy`] (the SEP-2549
/// `CacheableResult` surface: the four `*/list` results plus
/// `resources/read`). The dispatcher uses this to fill the server's configured
/// default when a handler didn't set one.
///
/// Sealed: the cacheable results are the spec's, so the set is closed.
pub trait Cacheable: sealed::Sealed {
    /// The result's cache policy slot (`None` = use the server default).
    fn cache_policy_mut(&mut self) -> &mut Option<CachePolicy>;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::ListToolsResult {}
    impl Sealed for super::ListResourcesResult {}
    impl Sealed for super::ReadResourceResult {}
    impl Sealed for super::ListResourceTemplatesResult {}
    impl Sealed for super::ListPromptsResult {}
}

mod capabilities;
mod completions;
mod convert;
mod elicitation;
mod prompts;
mod resources;
mod roots;
mod sampling;
mod tools;

pub use capabilities::*;
pub use completions::*;
pub(crate) use convert::undeclared;
pub use elicitation::*;
pub use prompts::*;
pub use resources::*;
pub use roots::*;
pub use sampling::*;
pub use tools::*;

#[cfg(test)]
mod tests;
