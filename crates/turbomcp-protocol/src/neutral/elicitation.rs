use super::*;

// ---- elicitation (client interaction) ------------------------------------------

/// What a handler asks the user for via `ctx.client.elicit(…)` (form mode).
///
/// On the draft this is packaged into an `InputRequiredResult` (MRTR,
/// SEP-2322); on `2025-11-25` it goes out as an inline `elicitation/create`
/// request. For URL-mode (out-of-band) elicitation see [`ElicitUrlParams`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ElicitParams {
    /// The message presented to the user describing what is being requested.
    pub message: String,
    /// The requested form schema — the spec's restricted JSON Schema subset
    /// (top-level primitive properties only, no nesting).
    pub requested_schema: Value,
}

impl ElicitParams {
    /// An elicitation showing `message` and requesting `requested_schema`.
    pub fn new(message: impl Into<String>, requested_schema: Value) -> Self {
        Self {
            message: message.into(),
            requested_schema,
        }
    }

    /// Check [`requested_schema`](Self::requested_schema) against the spec's
    /// restricted subset: a flat object whose properties are primitives, plus
    /// the one array form (a string-enum multi-select).
    ///
    /// The server runs this before sending. A client cannot render what the
    /// subset excludes, so a nested object comes back as an empty form with
    /// nothing said about why — naming the property here is the difference
    /// between a two-minute fix and an afternoon.
    ///
    /// # Errors
    /// Invalid params naming the first property outside the subset.
    pub fn validate(&self) -> Result<(), McpError> {
        validate_requested_schema(&self.requested_schema, false).map_err(McpError::invalid_params)
    }

    /// [`validate`](Self::validate) for the revision the request will go out
    /// on. `2025-06-18` predates SEP-1330: its forms have no multi-select and
    /// no titled options, only the plain primitives and a string `enum`.
    ///
    /// # Errors
    /// Invalid params naming the first property that revision cannot render.
    pub fn validate_for(&self, version: &ProtocolVersion) -> Result<(), McpError> {
        validate_requested_schema(
            &self.requested_schema,
            matches!(version, ProtocolVersion::V2025_06_18),
        )
        .map_err(McpError::invalid_params)
    }
}

/// A URL-mode elicitation (`mode: "url"`): the client shows `message` and
/// directs the user to `url` (e.g. an OAuth consent page); the response carries
/// an [`ElicitAction`] but no form content.
///
/// `elicitation_id` is a server-unique opaque id that `2025-11-25` requires,
/// pairing it with `notifications/elicitation/complete`; the server mints one
/// there when unset. The `2026-07-28` schema has neither, so it's absent on
/// that wire.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ElicitUrlParams {
    /// The message explaining why the interaction is needed.
    pub message: String,
    /// A server-unique opaque id (minted when unset; see the type docs).
    pub elicitation_id: Option<String>,
    /// The URL the user should navigate to.
    pub url: String,
}

impl ElicitUrlParams {
    /// A URL-mode elicitation showing `message` and directing the user to `url`.
    pub fn new(message: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            elicitation_id: None,
            url: url.into(),
        }
    }

    /// Set an explicit elicitation id (one is minted when unset). Clients
    /// treat it as opaque; `notifications/elicitation/complete` references it.
    #[must_use]
    pub fn with_elicitation_id(mut self, id: impl Into<String>) -> Self {
        self.elicitation_id = Some(id.into());
        self
    }
}

/// The user's action in response to an elicitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ElicitAction {
    /// The user submitted the form / confirmed the action.
    Accept,
    /// The user explicitly declined.
    Decline,
    /// The user dismissed without an explicit choice.
    Cancel,
}

/// The primitive JSON Schema types a form-mode elicitation may request.
///
/// "Form mode elicitation schemas are limited to flat objects with primitive
/// properties only … complex nested structures, arrays of objects (beyond
/// enums), and other advanced JSON Schema features are intentionally not
/// supported to simplify client user experience."
const ELICIT_PRIMITIVES: [&str; 4] = ["string", "number", "integer", "boolean"];

/// Check a form-mode `requestedSchema` against the spec's restricted subset,
/// and against the schema budget every compile site shares.
///
/// A client cannot render what the subset excludes, so a server that sends a
/// nested object gets back an empty form and no explanation. Catching it where
/// the request is built names the offending property instead. The client runs
/// the same check on what it receives, before compiling the schema to hold
/// the answer to it.
///
/// # Errors
/// A description of the first property that falls outside the subset.
fn validate_requested_schema(schema: &Value, primitives_only: bool) -> Result<(), String> {
    if !turbomcp_core::budget::schema_within_budget(schema) {
        return Err(alloc::format!(
            "requestedSchema exceeds the schema budget ({})",
            turbomcp_core::budget::SchemaBudget
        ));
    }
    // The wire type makes both `type` and `properties` required, so this is
    // the schema's own floor rather than an extra rule.
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("requestedSchema must be an object schema (`type: \"object\"`)".into());
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Err("requestedSchema must carry a `properties` object".into());
    };
    for (name, property) in properties {
        let Some(ty) = property.get("type").and_then(Value::as_str) else {
            return Err(alloc::format!(
                "requestedSchema property `{name}` has no `type`; the form subset \
                 has no place for a `$ref`, `oneOf` or an untyped property"
            ));
        };
        if ELICIT_PRIMITIVES.contains(&ty) {
            if property.get("$ref").is_some()
                || property.get("allOf").is_some()
                || property.get("properties").is_some()
            {
                return Err(alloc::format!(
                    "requestedSchema property `{name}` uses disallowed schema keywords (`$ref`, `allOf`, or `properties`)"
                ));
            }
            if primitives_only
                && (property.get("oneOf").is_some() || property.get("anyOf").is_some())
            {
                return Err(alloc::format!(
                    "requestedSchema property `{name}` uses titled options (`oneOf`/`anyOf`), \
                     which 2025-06-18 forms do not have; use a plain string `enum`"
                ));
            }
            continue;
        }
        // The one non-primitive the subset allows: a multi-select, which is an
        // array whose items are a string enum.
        if ty == "array" && primitives_only {
            return Err(alloc::format!(
                "requestedSchema property `{name}` is a multi-select, which 2025-06-18 \
                 forms do not have"
            ));
        }
        if ty == "array" {
            // SEP-1330 spells a multi-select two ways: a plain string `enum`,
            // or an `anyOf` of `{const, title}` alternatives when the options
            // need display labels. Both are still a closed list of scalars,
            // which is what keeps the form renderable.
            if property.get("items").is_some_and(is_enum_items) {
                continue;
            }
            return Err(alloc::format!(
                "requestedSchema property `{name}` is an array, which the form \
                 subset allows only as a multi-select (`items` must be a string \
                 `enum`, or an `anyOf` of `const` alternatives)"
            ));
        }
        return Err(alloc::format!(
            "requestedSchema property `{name}` has type `{ty}`; the form subset \
             is flat and primitive ({ELICIT_PRIMITIVES:?}, plus a string-enum array)"
        ));
    }
    Ok(())
}

/// Whether a multi-select's `items` is a closed list of scalars, in either
/// shape SEP-1330 defines.
fn is_enum_items(items: &Value) -> bool {
    let plain_enum = items.get("type").and_then(Value::as_str) == Some("string")
        && items
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Value::is_string));
    let labelled = items
        .get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|alts| {
            !alts.is_empty()
                && alts.iter().all(|a| {
                    a.get("const").is_some_and(Value::is_string)
                        && a.get("title").is_some_and(Value::is_string)
                })
        });
    plain_enum || labelled
}

/// What the client answered to an elicitation.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ElicitOutcome {
    /// The user's action.
    pub action: ElicitAction,
    /// Submitted form values (present only on `Accept` in form mode).
    pub content: Map<String, Value>,
    /// Arbitrary `_meta`. Empty = absent on the wire.
    pub meta: Map<String, Value>,
    /// Top-level keys no revision defines, carried through so a gateway
    /// relays them; a key a revision declares is never written from here.
    pub extra: Map<String, Value>,
}

impl ElicitOutcome {
    /// An outcome with the given action and submitted content.
    #[must_use]
    pub fn new(action: ElicitAction, content: Map<String, Value>) -> Self {
        Self {
            action,
            content,
            meta: Map::new(),
            extra: Map::new(),
        }
    }

    /// Add one `_meta` entry (builder style).
    #[must_use]
    pub fn with_meta_entry(mut self, key: impl Into<String>, value: Value) -> Self {
        self.meta.insert(key.into(), value);
        self
    }

    /// Render for `version`. `content` goes out only on `Accept`; a URL-mode
    /// answer has none, so its sender removes it.
    #[must_use]
    pub fn to_wire(&self, version: &ProtocolVersion) -> Value {
        let mut out = Map::new();
        let action = match self.action {
            ElicitAction::Accept => "accept",
            ElicitAction::Decline => "decline",
            ElicitAction::Cancel => "cancel",
        };
        out.insert("action".into(), Value::String(action.into()));
        if self.action == ElicitAction::Accept {
            out.insert("content".into(), Value::Object(self.content.clone()));
        }
        if !self.meta.is_empty() {
            out.insert("_meta".into(), Value::Object(self.meta.clone()));
        }
        write_extra(&mut out, &self.extra, declared!(ElicitResult, version));
        Value::Object(out)
    }

    /// Parse a client's answer. Submitted content counts only on `Accept`.
    ///
    /// # Errors
    /// Invalid params: a missing or unknown `action`, or a `content` that
    /// isn't an object.
    pub fn from_wire(value: &Value) -> Result<Self, McpError> {
        let invalid =
            |why: &str| McpError::invalid_params(alloc::format!("invalid elicit response: {why}"));
        let obj = value
            .as_object()
            .ok_or_else(|| invalid("an elicitation result must be an object"))?;
        let action = match obj.get("action").and_then(Value::as_str) {
            Some("accept") => ElicitAction::Accept,
            Some("decline") => ElicitAction::Decline,
            Some("cancel") => ElicitAction::Cancel,
            Some(other) => {
                return Err(invalid(&alloc::format!(
                    "unknown elicitation action `{other}`"
                )));
            }
            None => return Err(invalid("an elicitation result needs `action`")),
        };
        let content = match obj.get("content") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(content)) => content.clone(),
            Some(_) => return Err(invalid("elicitation `content` must be an object")),
        };
        Ok(Self {
            action,
            content: if action == ElicitAction::Accept {
                content
            } else {
                Map::new()
            },
            meta: obj
                .get("_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            extra: read_extra(obj, declared!(ElicitResult)),
        })
    }

    /// Whether the user accepted.
    #[must_use]
    pub fn accepted(&self) -> bool {
        self.action == ElicitAction::Accept
    }
}
