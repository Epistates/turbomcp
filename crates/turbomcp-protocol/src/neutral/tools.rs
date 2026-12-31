use super::*;

/// A tool the server offers, as `tools/list` reports it.
///
/// The `#[tool]` macro builds these from a method signature: `input_schema`
/// and `output_schema` are constructed by generated schema derivation code, so the advertised
/// contract can't drift from the handler that serves it.
///
/// (`PartialEq` only: the schemas are [`Value`]s, which may hold floats.)
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Tool {
    /// Programmatic identifier (what `tools/call` references).
    pub name: String,
    /// Optional human-facing display name.
    pub title: Option<String>,
    /// Optional natural-language description (a hint to the model).
    pub description: Option<String>,
    /// JSON Schema object describing the tool's arguments
    /// (e.g. `{"type":"object","properties":{…}}`).
    pub input_schema: Value,
    /// Optional JSON Schema object describing the tool's structured result
    /// (`structuredContent`). Generated from a `Json<T>` return type.
    pub output_schema: Option<Value>,
    /// Per-tool `2025-11-25` task support (`#[tool(task)]`). `None` leaves it to
    /// the server's global Tasks policy; the draft wire ignores it.
    pub task_support: Option<TaskSupport>,
    /// The handler starts the task itself (`#[tool(task, defer_task)]`): the
    /// call first runs synchronously, so it can gather input over
    /// `2026-07-28` MRTR rounds, and becomes a task only when the handler
    /// calls `ctx.task.start()` (SEP-2663's MRTR-then-task composition).
    /// Server-side only: no wire carries it, and a tool read off a wire has
    /// it unset.
    pub deferred_task: bool,
    /// Behavior hints for clients (`readOnlyHint`, `destructiveHint`, …).
    /// Hints, not guarantees — clients MUST NOT treat them as security
    /// boundaries. Carried losslessly on both wire versions.
    pub annotations: Option<ToolAnnotations>,
    /// Sized icons a client can display for this tool (both wire versions).
    pub icons: Vec<Icon>,
    /// Arbitrary `_meta` for this tool (namespaced keys per the spec's `_meta`
    /// conventions — e.g. server-local tags a catalog policy keys off).
    /// Empty = absent on the wire. Carried losslessly on both wire versions.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

/// Behavior hints describing a [`Tool`] to clients (the spec's
/// `ToolAnnotations`). Every field is a **hint**, not a guarantee: clients
/// must not rely on them for safety decisions about untrusted servers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolAnnotations {
    /// Human-readable title (display precedence: `Tool::title`, then this,
    /// then `Tool::name`).
    pub title: Option<String>,
    /// `true` = the tool does not modify its environment (default `false`).
    pub read_only_hint: Option<bool>,
    /// `true` = updates may be destructive; `false` = additive only.
    /// Meaningful only when not read-only (default `true`).
    pub destructive_hint: Option<bool>,
    /// `true` = repeat calls with the same arguments have no additional
    /// effect. Meaningful only when not read-only (default `false`).
    pub idempotent_hint: Option<bool>,
    /// `true` = interacts with an "open world" of external entities (e.g. web
    /// search); `false` = a closed domain (default `true`).
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    /// Annotations with every hint unset.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A human-readable title for the tool.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Mark the tool read-only (does not modify its environment).
    #[must_use]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only_hint = Some(read_only);
        self
    }

    /// Set the destructive hint.
    #[must_use]
    pub fn with_destructive(mut self, destructive: bool) -> Self {
        self.destructive_hint = Some(destructive);
        self
    }

    /// Set the idempotent hint.
    #[must_use]
    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent_hint = Some(idempotent);
        self
    }

    /// Set the open-world hint.
    #[must_use]
    pub fn with_open_world(mut self, open_world: bool) -> Self {
        self.open_world_hint = Some(open_world);
        self
    }
}

pub use turbomcp_core::{Icon, IconTheme};

impl Tool {
    /// A tool with the given name and argument schema; no title/description.
    pub fn new(name: impl Into<String>, input_schema: Value) -> Self {
        Self {
            extra: Map::new(),
            name: name.into(),
            title: None,
            description: None,
            input_schema,
            output_schema: None,
            task_support: None,
            deferred_task: false,
            annotations: None,
            icons: Vec::new(),
            meta: Map::new(),
        }
    }

    /// Set the behavior-hint annotations (builder style).
    #[must_use]
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Add a display icon (builder style).
    #[must_use]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.icons.push(icon);
        self
    }

    /// Set a namespaced `_meta` entry (builder style) — e.g.
    /// `.with_meta_entry("com.example/tags", json!(["read"]))`.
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

    /// Set the output schema (builder style) — the JSON Schema for the tool's
    /// `structuredContent`.
    #[must_use]
    pub fn with_output_schema(mut self, output_schema: Value) -> Self {
        self.output_schema = Some(output_schema);
        self
    }

    /// Set the per-tool task support (builder style) — `#[tool(task)]`.
    #[must_use]
    pub fn with_task_support(mut self, task_support: TaskSupport) -> Self {
        self.task_support = Some(task_support);
        self
    }

    /// Let the handler start the task itself (builder style) —
    /// `#[tool(task, defer_task)]`. See [`deferred_task`](Self::deferred_task).
    #[must_use]
    pub fn with_deferred_task(mut self) -> Self {
        self.deferred_task = true;
        self
    }

    /// Set the title (builder style).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// Maximum tool name length permitted by SEP-986 (`server/tools`).
pub const MAX_TOOL_NAME_LEN: usize = 128;

/// Issue reported by [`validate_tool_name`] when a tool name falls outside
/// SEP-986's naming rules (1–128 characters drawn from `[A-Za-z0-9_.-]`) or
/// carries leading/trailing punctuation discouraged for client portability.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToolNameWarning {
    /// The tool name is empty (must be 1–128 characters).
    Empty,
    /// The tool name exceeds 128 characters.
    TooLong {
        /// The actual character count.
        len: usize,
    },
    /// The tool name contains a character outside `[A-Za-z0-9_.-]`.
    InvalidChar {
        /// The first disallowed character encountered.
        ch: char,
    },
    /// The tool name starts or ends with `-` or `.`. Permitted by the
    /// character set, but advisory because some clients mishandle boundary
    /// punctuation.
    BoundaryPunctuation,
}

impl ToolNameWarning {
    /// Whether this finding is advisory only (the name still satisfies
    /// SEP-986's length and character-set rules).
    #[must_use]
    pub const fn is_advisory(&self) -> bool {
        matches!(self, Self::BoundaryPunctuation)
    }
}

impl core::fmt::Display for ToolNameWarning {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => f.write_str("tool name must not be empty"),
            Self::TooLong { len } => write!(
                f,
                "tool name is {len} characters; SEP-986 allows at most {MAX_TOOL_NAME_LEN}"
            ),
            Self::InvalidChar { ch } => write!(
                f,
                "tool name contains `{ch}`, which is outside SEP-986's allowed `[A-Za-z0-9_.-]` character set"
            ),
            Self::BoundaryPunctuation => f.write_str(
                "tool name starts or ends with `-` or `.`, which some MCP clients mishandle",
            ),
        }
    }
}

impl core::error::Error for ToolNameWarning {}

/// Validate a tool's wire name against SEP-986 (`server/tools`): 1–128
/// characters drawn from `[A-Za-z0-9_.-]`, plus an advisory
/// [`ToolNameWarning::BoundaryPunctuation`] warning when the name begins or
/// ends with `-` or `.`.
///
/// # Errors
/// Returns the first [`ToolNameWarning`] describing why the name violates
/// SEP-986 or triggers an interoperability advisory.
pub fn validate_tool_name(name: &str) -> Result<(), ToolNameWarning> {
    let len = name.chars().count();
    if len == 0 {
        return Err(ToolNameWarning::Empty);
    }
    if len > MAX_TOOL_NAME_LEN {
        return Err(ToolNameWarning::TooLong { len });
    }
    if let Some(ch) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    {
        return Err(ToolNameWarning::InvalidChar { ch });
    }
    if name.starts_with(['-', '.']) || name.ends_with(['-', '.']) {
        return Err(ToolNameWarning::BoundaryPunctuation);
    }
    Ok(())
}

/// Whether a tool `inputSchema` describes an object at its root, as every
/// revision requires (`inputSchema: { type: "object", … }`).
///
/// A root that omits `type` (`{"properties": {…}}`, a bare `oneOf`) or lists
/// several including `"object"` qualifies: the wire gets `type: "object"`
/// and a `tools/call`'s arguments are always an object, so validation reads
/// the same. A root typed anything else can't accept arguments at all; the
/// server refuses calls to such a tool as its own error.
pub fn is_object_root(schema: &Value) -> bool {
    match schema {
        Value::Bool(accepts) => *accepts,
        Value::Object(map) => admits_object(map),
        _ => false,
    }
}

fn admits_object(root: &Map<String, Value>) -> bool {
    match root.get("type") {
        None => true,
        Some(Value::String(t)) => t == "object",
        Some(Value::Array(types)) => types.iter().any(|t| t == "object"),
        Some(_) => false,
    }
}

/// A tool `inputSchema` as the wire spells it: `type: "object"` at the root.
/// A root [`is_object_root`] accepts keeps every other keyword; anything else
/// is advertised as the empty object schema (and refused when called).
pub(super) fn object_root(schema: Value) -> Value {
    let mut root = match schema {
        Value::Object(map) if admits_object(&map) => map,
        _ => Map::new(),
    };
    root.insert("type".into(), Value::String("object".into()));
    Value::Object(root)
}

/// Result of `tools/list`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ListToolsResult {
    /// The tools offered.
    pub tools: Vec<Tool>,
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

impl ListToolsResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A single-page result over `tools`.
    pub fn new(tools: Vec<Tool>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            tools,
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

impl Cacheable for ListToolsResult {
    fn cache_policy_mut(&mut self) -> &mut Option<CachePolicy> {
        &mut self.cache
    }
}

/// Decoded `tools/call` arguments (the framework strips wire `_meta` into
/// `RequestContext` before the handler sees this).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CallToolParams {
    /// Name of the tool to invoke.
    pub name: String,
    /// Arguments object (may be empty).
    pub arguments: Map<String, Value>,
}

impl CallToolParams {
    /// Construct from a tool name and arguments object.
    pub fn new(name: impl Into<String>, arguments: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            arguments,
        }
    }
}

/// Result of `tools/call`. Per spec, tool-level failure is `is_error`, *not* a
/// JSON-RPC error (so the model can see and self-correct).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CallToolResult {
    /// Unstructured result content.
    pub content: Vec<Content>,
    /// `true` if the tool itself failed.
    pub is_error: bool,
    /// Optional structured result conforming to the tool's output schema.
    pub structured_content: Option<Value>,
    /// The result's `_meta` (empty = absent on the wire). Keys under
    /// `io.modelcontextprotocol/` belong to the protocol and the framework
    /// sets them, so a handler's are not sent.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision of the spec defines here (a vendor's, an
    /// extension's), carried through so a gateway relays them. A key a
    /// revision declares is never written from here, so it can't shadow a field.
    pub extra: Map<String, Value>,
}

impl CallToolResult {
    /// Add one entry to the result's `_meta` (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// A successful result carrying the given content blocks (text, image, audio).
    pub fn new(content: Vec<Content>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            content,
            is_error: false,
            structured_content: None,
        }
    }

    /// A successful result carrying a single text block.
    pub fn text(s: impl Into<String>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            content: alloc::vec![Content::text(s)],
            is_error: false,
            structured_content: None,
        }
    }

    /// A failed result (`is_error = true`) carrying a single text block.
    pub fn error(s: impl Into<String>) -> Self {
        Self {
            extra: Map::new(),
            meta: Map::new(),
            content: alloc::vec![Content::text(s)],
            is_error: true,
            structured_content: None,
        }
    }

    /// `error` as the result of a tool that ran and failed: what any
    /// `tools/call` handler's error becomes unless it says the call could
    /// not be made at all.
    ///
    /// The spec has two channels and wants a tool's own failures in this one
    /// ("any errors that originate from the tool SHOULD be reported inside
    /// the result object, with `isError` set to true … otherwise, the LLM
    /// would not be able to see that an error occurred"). The model reads
    /// the text: the error's [`Display`](core::fmt::Display), so its message
    /// with the kind in front of it. The client reads `_meta`:
    ///
    /// | key | value |
    /// |-----|-------|
    /// | [`io.turbomcp/errorKind`](turbomcp_core::meta::keys::ERROR_KIND) | [`McpErrorKind::name`](turbomcp_core::McpErrorKind::name) (`invalid_params`, `resource_not_found`, …) |
    /// | [`io.turbomcp/errorData`](turbomcp_core::meta::keys::ERROR_DATA) | [`McpError::jsonrpc_data`]: the data attached with [`McpError::with_data`] and any the spec defines for the kind; absent when there is none |
    ///
    /// Safe by default, as [`McpError::to_jsonrpc_error`] is: an internal
    /// error's text is `"Internal error"`, since its detail is usually a
    /// cause chain no model or client should see. Its data, which a handler
    /// attached on purpose, is kept.
    ///
    /// ```
    /// # use turbomcp_core::McpError;
    /// # use turbomcp_protocol::neutral::CallToolResult;
    /// let error = McpError::invalid_params("the date must be in the future")
    ///     .with_data(serde_json::json!({ "field": "departure" }));
    /// let result = CallToolResult::from_error(&error);
    /// assert!(result.is_error);
    /// assert_eq!(result.meta["io.turbomcp/errorKind"], "invalid_params");
    /// assert_eq!(result.meta["io.turbomcp/errorData"]["field"], "departure");
    /// ```
    #[must_use]
    pub fn from_error(error: &McpError) -> Self {
        let text = if matches!(error.kind(), turbomcp_core::McpErrorKind::Internal) {
            String::from("Internal error")
        } else {
            error.to_string()
        };
        let mut result = Self::error(text).with_meta_entry(
            turbomcp_core::meta::keys::ERROR_KIND,
            Value::from(error.kind().name()),
        );
        if let Some(data) = error.jsonrpc_data() {
            result
                .meta
                .insert(turbomcp_core::meta::keys::ERROR_DATA.into(), data);
        }
        result
    }

    /// The result's text blocks, joined by newlines; `None` if it has none.
    #[must_use]
    pub fn text_content(&self) -> Option<String> {
        let mut texts = self.content.iter().filter_map(|block| match block {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let first = texts.next()?;
        let Some(second) = texts.next() else {
            return Some(first.into());
        };
        let mut out = String::with_capacity(first.len() + 1 + second.len());
        out.push_str(first);
        out.push('\n');
        out.push_str(second);
        for text in texts {
            out.push('\n');
            out.push_str(text);
        }
        Some(out)
    }

    /// The structured result as `T`; `Ok(None)` if the tool returned none.
    ///
    /// # Errors
    /// If `structuredContent` doesn't deserialize as `T`.
    pub fn structured<T: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<Option<T>, serde_json::Error> {
        self.structured_content
            .as_ref()
            .map(T::deserialize)
            .transpose()
    }

    /// `Err(self)` if the tool failed (`is_error`), for `?` in code that treats
    /// a tool failure as an error rather than a result to show a model.
    ///
    /// # Errors
    /// When [`is_error`](Self::is_error) is set.
    // Both sides are the same value: boxing the error would only make every
    // caller unbox it.
    #[allow(clippy::result_large_err)]
    pub fn into_result(self) -> Result<Self, Self> {
        if self.is_error { Err(self) } else { Ok(self) }
    }
}
