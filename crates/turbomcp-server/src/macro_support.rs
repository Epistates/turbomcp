//! Support items called by `#[server]`-generated code. Not part of the stable
//! API — do not depend on it directly.

pub use schemars;
pub use serde;
pub use serde_json;

use serde_json::Value;

/// A prompt argument or template capture as a handler's parameter type:
/// anything [`FromStr`](core::str::FromStr), so `n: u32` or
/// `when: chrono::NaiveDate` work, with a failure answered as invalid
/// params naming the argument.
///
/// # Errors
/// [`McpError::invalid_params`](turbomcp_core::McpError) when `value`
/// doesn't parse.
pub fn parse_argument<T>(name: &str, value: &str) -> turbomcp_core::McpResult<T>
where
    T: ArgumentType,
{
    value
        .parse::<T>()
        .map_err(|e| turbomcp_core::McpError::invalid_params(format!("argument `{name}`: {e}")))
}

/// Deserialize a JSON argument map into `T`, keeping the offending field
/// path in the error message (via `serde_path_to_error`).
///
/// # Errors
/// A formatted error string naming the field path when deserialization fails.
pub fn decode_arguments<T: serde::de::DeserializeOwned>(
    arguments: serde_json::Map<String, Value>,
) -> Result<T, String> {
    serde_path_to_error::deserialize(Value::Object(arguments)).map_err(|e| e.to_string())
}

/// What a prompt argument or template capture can be: parsed from its
/// string form.
#[diagnostic::on_unimplemented(
    message = "a prompt argument or URI-template capture is parsed from a string, so `{Self}` must implement `FromStr` with a `Display` error",
    label = "not parseable from a string",
    note = "take a `String` and convert it yourself, or use `Params<T>` (prompts) for a structured input"
)]
pub trait ArgumentType: core::str::FromStr<Err: core::fmt::Display> {}
impl<T: core::str::FromStr<Err: core::fmt::Display>> ArgumentType for T {}

/// A prompt's arguments from the properties of `schema` (a
/// `Params<T>`'s): each property an argument, with its description, and
/// required when the schema requires it.
#[must_use]
pub fn prompt_arguments(schema: &Value) -> Vec<turbomcp_protocol::neutral::PromptArgument> {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| {
            props
                .iter()
                .map(|(name, prop)| {
                    let mut arg = turbomcp_protocol::neutral::PromptArgument::new(name.clone())
                        .with_required(required.contains(&name.as_str()));
                    if let Some(desc) = prop.get("description").and_then(Value::as_str) {
                        arg = arg.with_description(desc);
                    }
                    if let Some(title) = prop.get("title").and_then(Value::as_str) {
                        arg.title = Some(title.to_owned());
                    }
                    arg
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `info` with `icons` (`#[server(icon(…))]`), as the wire carries them.
#[must_use]
pub fn with_server_icons(
    mut info: turbomcp_core::Implementation,
    icons: Vec<turbomcp_protocol::neutral::Icon>,
) -> turbomcp_core::Implementation {
    info.icons = icons;
    info
}

/// The URI-template grammar, which `#[resource]` evaluates in a `const`
/// so a template the matcher can't read is a compile error.
pub use crate::uri_template::validate as validate_uri_template;

/// A component's description from its doc comment (`raw`, the doc
/// attributes joined by newlines), as a model should read it:
/// paragraphs reflowed onto one line each (doc comments are hard-wrapped
/// for editors, not for models), list items and code fences kept, and
/// everything from the first rustdoc-only section (`# Errors`,
/// `# Panics`, `# Safety`, `# Examples`) on dropped.
#[must_use]
pub fn doc_description(raw: &str) -> String {
    enum Block {
        Para(String),
        Item(String),
        Code(String),
    }
    let lines: Vec<&str> = raw.lines().collect();
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let is_section = |t: &str| {
        let heading = t.trim_start_matches('#');
        heading.len() < t.len()
            && t.len() - heading.len() <= 3
            && matches!(
                heading.trim(),
                "Errors" | "Panics" | "Safety" | "Examples" | "Example"
            )
    };
    let is_item = |t: &str| {
        t.starts_with("- ")
            || t.starts_with("* ")
            || t.split_once(". ")
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut blocks: Vec<Block> = Vec::new();
    let mut open: Option<Block> = None;
    let mut fence = false;
    for line in lines {
        // The indentation every line shares (a `/// ` comment's space) is
        // the comment's, not the text's.
        let shared = line.len() >= indent
            && line.as_bytes()[..indent]
                .iter()
                .all(u8::is_ascii_whitespace);
        let line = if shared {
            &line[indent..]
        } else {
            line.trim_start()
        };
        let t = line.trim_end();
        if t.trim_start().starts_with("```") {
            if let Some(Block::Code(code)) = &mut open {
                code.push('\n');
                code.push_str(t);
                blocks.extend(open.take());
            } else {
                blocks.extend(open.take());
                open = Some(Block::Code(t.to_owned()));
            }
            fence = !fence;
            continue;
        }
        if fence {
            if let Some(Block::Code(code)) = &mut open {
                code.push('\n');
                code.push_str(t);
            }
            continue;
        }
        let t = t.trim_start();
        if is_section(t) {
            break;
        }
        if t.is_empty() {
            blocks.extend(open.take());
        } else if is_item(t) {
            blocks.extend(open.take());
            open = Some(Block::Item(t.to_owned()));
        } else {
            match &mut open {
                Some(Block::Para(text) | Block::Item(text)) => {
                    text.push(' ');
                    text.push_str(t);
                }
                _ => {
                    blocks.extend(open.take());
                    open = Some(Block::Para(t.to_owned()));
                }
            }
        }
    }
    blocks.extend(open);
    let mut out = String::new();
    let mut last_item = false;
    for block in blocks {
        let (text, item) = match block {
            Block::Para(t) | Block::Code(t) => (t, false),
            Block::Item(t) => (t, true),
        };
        if !out.is_empty() {
            out.push_str(if item && last_item { "\n" } else { "\n\n" });
        }
        out.push_str(&text);
        last_item = item;
    }
    out
}

/// Strip the schemars `title` bookkeeping (the arg-struct's Rust name, which
/// is noise on a tool input schema). The `$schema` dialect declaration is
/// **kept** — the MCP spec (and the official conformance suite) expect a tool
/// `inputSchema` to advertise its JSON Schema dialect
/// (`https://json-schema.org/draft/2020-12/schema`).
#[must_use]
pub fn normalize_input_schema(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("title");
    }
    v
}

/// Close a generated object schema to additional properties. A tool
/// `inputSchema` forbids unknown arguments — the function-calling norm (it
/// keeps models from inventing parameters) and what the official MCP
/// conformance suite's json-schema-2020-12 scenario checks. The
/// dispatcher validates arguments against this schema, so an unknown
/// argument is answered as invalid arguments (a tool error the model can
/// correct), not silently dropped. No-op unless the root is an `object`
/// that hasn't already set `additionalProperties`.
#[must_use]
pub fn close_object_schema(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut()
        && obj.get("type").and_then(Value::as_str) == Some("object")
        && !obj.contains_key("additionalProperties")
    {
        obj.insert("additionalProperties".into(), Value::Bool(false));
    }
    v
}

/// Merge the `#[tool(schema_extend = "…")]` keywords into a generated
/// `inputSchema`.
///
/// The point is to state what a Rust signature can't (cross-field rules
/// like `allOf` / `anyOf` / `if` / `then` / `else`, per-property
/// constraints, an `$anchor`), which SEP-2106 requires a server to carry
/// through untouched. Objects merge recursively and the caller's value
/// wins at the leaves, so `{"properties":{"age":{"minimum":18}}}` adds a
/// bound to `age` and keeps every other property. (A top-level replace
/// used to swap out the whole `properties` map, leaving the others
/// required but forbidden by `additionalProperties: false`: a tool no
/// call could satisfy.) `required` is the union of both lists. The macro
/// already parsed `extra` at compile time, so a parse failure here is
/// unreachable and leaves the schema as-is rather than panicking in a
/// handler's list path.
#[must_use]
pub fn extend_object_schema(mut v: Value, extra: &str) -> Value {
    let Ok(add @ Value::Object(_)) = serde_json::from_str::<Value>(extra) else {
        return v;
    };
    merge(&mut v, add);
    return v;

    fn merge(base: &mut Value, add: Value) {
        let (Value::Object(base), Value::Object(add)) = (&mut *base, &add) else {
            *base = add;
            return;
        };
        for (key, value) in add {
            match (key.as_str(), base.get_mut(key)) {
                ("required", Some(Value::Array(have))) => {
                    for name in value.as_array().into_iter().flatten() {
                        if !have.contains(name) {
                            have.push(name.clone());
                        }
                    }
                }
                (_, Some(existing)) => merge(existing, value.clone()),
                (_, None) => {
                    base.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// The parameter types `#[mcp_header]` accepts: "MUST only be applied to
/// parameters with primitive types (integer, string, boolean). Parameters
/// with type `number` are not permitted." `Option` of one is fine too;
/// an absent value just omits the header.
#[diagnostic::on_unimplemented(
    message = "`#[mcp_header]` requires a string, bool or integer of at most 64 bits (or an `Option` of one), not `{Self}`",
    label = "not a header-safe primitive",
    note = "headers carry primitives only; `number` (f32/f64), 128-bit integers (beyond JSON's) and structured types are not permitted"
)]
pub trait HeaderParam: sealed::Sealed {}

mod sealed {
    pub trait Sealed {}
}

macro_rules! header_params {
    ($($ty:ty),*) => {$(
        impl sealed::Sealed for $ty {}
        impl HeaderParam for $ty {}
    )*};
}
header_params!(
    String, bool, i8, i16, i32, i64, isize, u8, u16, u32, u64, usize
);
impl<T: HeaderParam> sealed::Sealed for Option<T> {}
impl<T: HeaderParam> HeaderParam for Option<T> {}

/// Compile-time check that a `#[mcp_header]` parameter is a
/// [`HeaderParam`]; the macro emits a call spanned at the parameter.
pub fn assert_header_param<T: HeaderParam>() {}

/// Mark a property as an MCP header parameter (SEP-2243). The annotation
/// value is the **name portion** of the mirrored `Mcp-Param-{name}` header
/// (the transports spec made `x-mcp-header` a string; the earlier boolean
/// form is obsolete) — we use the property name itself, which satisfies
/// the spec's constraints (RFC 9110 tchar, case-insensitively unique
/// within one schema) for any valid Rust identifier.
///
/// An `Option<T>` parameter renders as `"type": [T, "null"]`, which a
/// strict client reads as "not a primitive" and drops the tool over. The
/// parameter is already optional by being absent from `required`, so the
/// `null` is removed and the property is typed as the plain primitive.
///
/// An integer is bounded to the range a header can carry: "Integer values
/// MUST be within the safe range for JavaScript (−2^53+1 to 2^53−1)", so
/// a `u64` or `i64` parameter states the limit its schema must hold to.
pub fn mark_mcp_header(schema: &mut Value, property: &str) {
    if let Some(prop) = schema
        .get_mut("properties")
        .and_then(|p| p.get_mut(property))
        .and_then(Value::as_object_mut)
    {
        if let Some(Value::Array(types)) = prop.get("type") {
            let non_null: Vec<&Value> = types.iter().filter(|t| *t != "null").collect();
            if let [only] = non_null.as_slice() {
                let only = (*only).clone();
                prop.insert("type".into(), only);
            }
        }
        debug_assert!(
            matches!(
                prop.get("type").and_then(Value::as_str),
                Some("string" | "integer" | "boolean")
            ),
            "#[mcp_header] on a non-primitive property: {prop:?}"
        );
        if prop.get("type").and_then(Value::as_str) == Some("integer") {
            const SAFE: i64 = (1 << 53) - 1;
            let min = prop.get("minimum").and_then(Value::as_i64).unwrap_or(-SAFE);
            let max = prop.get("maximum").and_then(Value::as_i64).unwrap_or(SAFE);
            prop.insert("minimum".into(), Value::from(min.max(-SAFE)));
            prop.insert("maximum".into(), Value::from(max.min(SAFE)));
        }
        prop.insert("x-mcp-header".into(), Value::String(property.to_owned()));
    }
}

/// Match a concrete `uri` against an RFC 6570 URI template, returning the
/// decoded variables it binds (in template order) on a match. Every
/// operator is supported; see [`UriTemplate`](crate::UriTemplate). Returns
/// `None` if the template is malformed, over the matcher's limits, or
/// doesn't match. Templates are compiled once and cached
/// ([`UriTemplate::cached`](crate::UriTemplate::cached)).
#[must_use]
pub fn match_uri_template(template: &str, uri: &str) -> Option<Vec<(String, String)>> {
    crate::UriTemplate::cached(template).ok()?.matches(uri)
}
