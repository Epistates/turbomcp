use super::*;

// ---- server capabilities --------------------------------------------------

/// What a server declared it offers, as a client reads it: from
/// `initialize` on a stateful revision, from `server/discover` on
/// `2026-07-28`. The shared names are typed; what one revision alone has
/// (`2025-11-25`'s core `tasks`, `2026-07-28`'s `extensions`) is carried as
/// sent.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ServerCapabilities {
    /// `tools`, if declared.
    pub tools: Option<ListChangedCapability>,
    /// `resources`, if declared.
    pub resources: Option<ResourcesCapability>,
    /// `prompts`, if declared.
    pub prompts: Option<ListChangedCapability>,
    /// Whether `logging` is declared.
    pub logging: bool,
    /// Whether `completions` is declared.
    pub completions: bool,
    /// Core Tasks (`2025-11-25`), as sent.
    pub tasks: Option<Value>,
    /// Extensions (`2026-07-28`), by id, as sent.
    pub extensions: BTreeMap<String, Value>,
    /// Non-standard capabilities, as sent.
    pub experimental: BTreeMap<String, Value>,
}

/// A capability whose only sub-capability is `listChanged`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListChangedCapability {
    /// The server sends `notifications/*/list_changed` for it.
    pub list_changed: bool,
}

/// The `resources` capability.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResourcesCapability {
    /// The server takes `resources/subscribe` (stateful revisions).
    pub subscribe: bool,
    /// The server sends `notifications/resources/list_changed`.
    pub list_changed: bool,
}

impl ServerCapabilities {
    /// Read a capabilities object as any revision sends it. Absent or
    /// malformed members read as undeclared.
    #[must_use]
    pub fn from_wire(capabilities: &Value) -> Self {
        let flag = |v: &Value, key: &str| v.get(key).and_then(Value::as_bool).unwrap_or(false);
        let declared = |key: &str| capabilities.get(key).filter(|v| v.is_object());
        let map = |key: &str| -> BTreeMap<String, Value> {
            capabilities
                .get(key)
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default()
        };
        Self {
            tools: declared("tools").map(|v| ListChangedCapability {
                list_changed: flag(v, "listChanged"),
            }),
            resources: declared("resources").map(|v| ResourcesCapability {
                subscribe: flag(v, "subscribe"),
                list_changed: flag(v, "listChanged"),
            }),
            prompts: declared("prompts").map(|v| ListChangedCapability {
                list_changed: flag(v, "listChanged"),
            }),
            logging: declared("logging").is_some(),
            completions: declared("completions").is_some(),
            tasks: declared("tasks").cloned(),
            extensions: map("extensions"),
            experimental: map("experimental"),
        }
    }
}

// ---- client capabilities --------------------------------------------------

/// What a client can answer when the server calls back.
///
/// Derived from which handlers a client registers rather than written by hand,
/// for the same reason `#[server]` derives the server's: a capability object
/// that disagrees with the implementation is a bug neither side can see. Over-
/// declaring makes the server send requests the client refuses; under-declaring
/// makes it skip features the client implements, silently, because refusing to
/// send what was not declared is a spec MUST (SEP-2322) and the server obeys it.
///
/// The *sub*-capabilities matter as much as the top-level ones: a client that
/// declares `elicitation` without `url` is saying it can render a form and not
/// a consent page, and a server that ignores the difference will strand the
/// user on an interaction they were never shown.
///
/// Render with [`to_wire`](Self::to_wire), which drops what a revision predates
/// (`2025-06-18` has no elicitation or sampling sub-capabilities; `2026-07-28`
/// has no `roots.listChanged`) so one declaration is correct on every wire.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientCapabilities {
    /// Set when the client can answer `elicitation/create`.
    pub elicitation: Option<ElicitationCapability>,
    /// Set when the client can answer `sampling/createMessage`.
    pub sampling: Option<SamplingCapability>,
    /// Set when the client can answer `roots/list`.
    pub roots: Option<RootsCapability>,
    /// Non-standard capabilities, passed through untouched.
    pub experimental: Option<Map<String, Value>>,
    /// Extensions this client participates in, keyed by extension id. On
    /// `2025-11-25` this travels as an extension extra (the schema has no
    /// named field); on `2025-06-18` it is dropped.
    pub extensions: Option<Map<String, Value>>,
}

/// Which elicitation modes a client can present.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ElicitationCapability {
    /// The client can render a form from `requestedSchema`.
    pub form: bool,
    /// The client can send the user out of band to a URL.
    pub url: bool,
}

/// Which sampling features a client supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SamplingCapability {
    /// The client honours `includeContext`. Undeclared, the spec says servers
    /// SHOULD send only `includeContext: "none"` (or omit it).
    pub context: bool,
    /// The client honours `tools` / `toolChoice` (agentic sampling).
    pub tools: bool,
}

/// How a client exposes its roots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RootsCapability {
    /// The client emits `notifications/roots/list_changed` when its roots
    /// change. Not part of the `2026-07-28` shape, so dropped on that wire.
    pub list_changed: bool,
}

impl ElicitationCapability {
    /// A client that can render a form but not navigate to a URL.
    #[must_use]
    pub fn form() -> Self {
        Self {
            form: true,
            url: false,
        }
    }

    /// Declare URL-mode support.
    #[must_use]
    pub fn with_url(mut self, url: bool) -> Self {
        self.url = url;
        self
    }
}

impl SamplingCapability {
    /// Sampling with neither `context` nor `tools`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare that the client honours `includeContext`.
    #[must_use]
    pub fn with_context(mut self, context: bool) -> Self {
        self.context = context;
        self
    }

    /// Declare that the client honours `tools` / `toolChoice`.
    #[must_use]
    pub fn with_tools(mut self, tools: bool) -> Self {
        self.tools = tools;
        self
    }
}

impl RootsCapability {
    /// Roots without change notifications.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare that the client emits `notifications/roots/list_changed`.
    #[must_use]
    pub fn with_list_changed(mut self, list_changed: bool) -> Self {
        self.list_changed = list_changed;
        self
    }
}

impl ClientCapabilities {
    /// An empty declaration: the client answers no server→client requests.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Render for `version`, dropping the fields that revision predates.
    ///
    /// Always an object, never `null`: "I support nothing" is `{}`, which is a
    /// statement, where a missing `capabilities` is a malformed handshake.
    #[must_use]
    pub fn to_wire(&self, version: &ProtocolVersion) -> Value {
        // `2025-06-18` and earlier predate the elicitation/sampling
        // sub-objects; declaring a sub-object there would assert something
        // their schema cannot express.
        let sub_capabilities = version.supports_url_elicitation();
        let mut out = Map::new();
        if let Some(e) = self.elicitation.filter(|_| version.supports_elicitation()) {
            let mut o = Map::new();
            if sub_capabilities {
                if e.form {
                    o.insert("form".into(), Value::Object(Map::new()));
                }
                if e.url {
                    o.insert("url".into(), Value::Object(Map::new()));
                }
            }
            out.insert("elicitation".into(), Value::Object(o));
        }
        if let Some(s) = self.sampling {
            let mut o = Map::new();
            if version.supports_agentic_sampling() {
                if s.context {
                    o.insert("context".into(), Value::Object(Map::new()));
                }
                if s.tools {
                    o.insert("tools".into(), Value::Object(Map::new()));
                }
            }
            out.insert("sampling".into(), Value::Object(o));
        }
        if let Some(r) = self.roots {
            let mut o = Map::new();
            // `2026-07-28` dropped `listChanged` from the roots capability.
            if r.list_changed && version.is_stateful() {
                o.insert("listChanged".into(), Value::Bool(true));
            }
            out.insert("roots".into(), Value::Object(o));
        }
        if let Some(x) = &self.experimental
            && !x.is_empty()
        {
            out.insert("experimental".into(), Value::Object(x.clone()));
        }
        if let Some(x) = &self.extensions
            && !x.is_empty()
            && (version.supports_extensions() || *version == ProtocolVersion::V2025_11_25)
        {
            out.insert("extensions".into(), Value::Object(x.clone()));
        }
        Value::Object(out)
    }
}
