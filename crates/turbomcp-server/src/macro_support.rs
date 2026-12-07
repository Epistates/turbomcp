//! Support items called by `#[server]`-generated code. Not part of the stable
//! API — do not depend on it directly.

pub use schemars;
pub use serde;
pub use serde_json;

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use parking_lot::RwLock;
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

/// A tool, resource, template or prompt definition of a generic `#[server]`
/// impl, built once per server type and shared after.
///
/// A concrete server keeps each definition in a `static`, but a `static`
/// inside a generic impl is one for every instantiation, so it can't hold a
/// definition whose schema depends on the type parameters. Without this,
/// every `tools/call` on a generic server re-ran schemars for its tool, and
/// the fresh `Arc` missed the validator cache, which is keyed by pointer.
/// `key` names the definition within the server type (the macro passes the
/// name of its hidden builder fn).
pub fn built_once<S: 'static, T: Send + Sync + 'static>(
    key: &'static str,
    build: impl FnOnce() -> Arc<T>,
) -> Arc<T> {
    type Built = HashMap<(TypeId, TypeId, &'static str), Arc<dyn Any + Send + Sync>>;
    static BUILT: LazyLock<RwLock<Built>> = LazyLock::new(Default::default);
    let key = (TypeId::of::<S>(), TypeId::of::<T>(), key);
    let found = BUILT.read().get(&key).cloned();
    // The key holds `T`'s id, so the downcast can't fail; a miss builds.
    if let Some(Ok(done)) = found.map(Arc::downcast::<T>) {
        return done;
    }
    let made = build();
    let kept = Arc::clone(
        BUILT
            .write()
            .entry(key)
            .or_insert_with(|| Arc::clone(&made) as Arc<dyn Any + Send + Sync>),
    );
    kept.downcast::<T>().unwrap_or(made)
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

/// Deserialize a prompt's arguments into `T` (a prompt's `Params<T>`),
/// keeping the offending field path in the error message.
///
/// Prompt arguments are all strings, so each is read as the field it lands
/// in asks: a number, `bool` or `char` field parses the string (`"3"` reads
/// as a `u8`, as a per-argument `n: u8` does); a string field and a unit
/// enum variant take it as it is; a sequence, map or struct field parses it
/// as JSON. A field of a type with no string form fails with its path.
///
/// # Errors
/// A formatted error string naming the field path when deserialization fails.
pub fn decode_prompt_arguments<T: serde::de::DeserializeOwned>(
    arguments: std::collections::BTreeMap<String, String>,
) -> Result<T, String> {
    let fields: serde::de::value::MapDeserializer<'_, _, serde::de::value::Error> =
        serde::de::value::MapDeserializer::new(
            arguments
                .into_iter()
                .map(|(name, value)| (name, prompt_value::Arg(value))),
        );
    serde_path_to_error::deserialize(fields).map_err(|e| e.to_string())
}

mod prompt_value {
    use serde::de::{self, IntoDeserializer, Visitor};
    use serde::forward_to_deserialize_any;

    /// One prompt argument's string, read as the type that receives it.
    pub(super) struct Arg(pub(super) String);

    impl<'de> IntoDeserializer<'de, de::value::Error> for Arg {
        type Deserializer = Self;

        fn into_deserializer(self) -> Self {
            self
        }
    }

    /// `visit_$ty(self.0.parse()?)` for each scalar the string's text
    /// parses to.
    macro_rules! parsed {
        ($($deserialize:ident => $visit:ident),* $(,)?) => {$(
            fn $deserialize<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                match self.0.trim().parse() {
                    Ok(v) => visitor.$visit(v),
                    Err(_) => Err(de::Error::invalid_value(
                        de::Unexpected::Str(&self.0),
                        &visitor,
                    )),
                }
            }
        )*};
    }

    impl Arg {
        /// The string parsed as JSON, for a structured field.
        fn json(&self) -> Result<serde_json::Value, de::value::Error> {
            serde_json::from_str(&self.0).map_err(de::Error::custom)
        }
    }

    impl<'de> de::Deserializer<'de> for Arg {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            visitor.visit_string(self.0)
        }

        parsed!(
            deserialize_bool => visit_bool,
            deserialize_i8 => visit_i8,
            deserialize_i16 => visit_i16,
            deserialize_i32 => visit_i32,
            deserialize_i64 => visit_i64,
            deserialize_i128 => visit_i128,
            deserialize_u8 => visit_u8,
            deserialize_u16 => visit_u16,
            deserialize_u32 => visit_u32,
            deserialize_u64 => visit_u64,
            deserialize_u128 => visit_u128,
            deserialize_f32 => visit_f32,
            deserialize_f64 => visit_f64,
            deserialize_char => visit_char,
        );

        fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            visitor.visit_some(self)
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            visitor.visit_newtype_struct(self)
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            name: &'static str,
            variants: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            // A unit variant by its name; anything with data as JSON.
            match self.json() {
                Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => value
                    .deserialize_enum(name, variants, visitor)
                    .map_err(de::Error::custom),
                _ => self
                    .0
                    .into_deserializer()
                    .deserialize_enum(name, variants, visitor),
            }
        }

        fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            de::Deserializer::deserialize_seq(self.json()?, visitor).map_err(de::Error::custom)
        }

        fn deserialize_tuple<V: Visitor<'de>>(
            self,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            de::Deserializer::deserialize_tuple(self.json()?, len, visitor)
                .map_err(de::Error::custom)
        }

        fn deserialize_tuple_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            de::Deserializer::deserialize_tuple_struct(self.json()?, name, len, visitor)
                .map_err(de::Error::custom)
        }

        fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            de::Deserializer::deserialize_map(self.json()?, visitor).map_err(de::Error::custom)
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            de::Deserializer::deserialize_struct(self.json()?, name, fields, visitor)
                .map_err(de::Error::custom)
        }

        forward_to_deserialize_any! {
            str string bytes byte_buf unit unit_struct identifier ignored_any
        }
    }
}

/// What a prompt argument or template capture can be: parsed from its
/// string form.
#[diagnostic::on_unimplemented(
    message = "a prompt argument or URI-template capture is parsed from a string, so `{Self}` must implement `FromStr` with a `Display` error",
    label = "not parseable from a string",
    note = "take a `String` and convert it yourself, or use `Params<T>` (prompts) for a structured input"
)]
pub trait ArgumentType: core::str::FromStr<Err: core::fmt::Display> {}
// Without `do_not_recommend`, rustc reports the blanket impl's unmet
// bound (`FromStr`, or `Display` on its error) instead of the message above.
#[diagnostic::do_not_recommend]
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

/// Close a generated object schema to properties it doesn't declare. A tool
/// `inputSchema` forbids unknown arguments: the function-calling norm (it
/// keeps models from inventing parameters) and what the official MCP
/// conformance suite's json-schema-2020-12 scenario checks. The
/// dispatcher validates arguments against this schema, so an unknown
/// argument is answered as invalid arguments (a tool error the model can
/// correct), not silently dropped.
///
/// A root gets `additionalProperties: false`, the keyword every
/// function-calling host understands, unless one of its applicators
/// (`allOf`, `anyOf`, `oneOf`, `$ref`, `if`/`then`/`else`,
/// `dependentSchemas`) declares a property the root's own `properties`
/// doesn't, as a `#[serde(flatten)]` enum's branches do. That root gets
/// `unevaluatedProperties: false` instead: `additionalProperties` sees only
/// the sibling `properties`, so it would refuse every field only a branch
/// declares, while `unevaluatedProperties` counts what the matching
/// branches evaluated. Branches that only constrain the root's own fields
/// (a `required` choice, an `if` on a value) keep `additionalProperties`;
/// a field named only by an `if` is a test, not a declaration.
///
/// No-op unless the root is an `object` that sets neither keyword itself.
#[must_use]
pub fn close_object_schema(mut v: Value) -> Value {
    if let Some(obj) = v.as_object()
        && obj.get("type").and_then(Value::as_str) == Some("object")
        && !obj.contains_key("additionalProperties")
        && !obj.contains_key("unevaluatedProperties")
    {
        let keyword = if branches_declare_more(obj, obj, 0) {
            "unevaluatedProperties"
        } else {
            "additionalProperties"
        };
        if let Some(obj) = v.as_object_mut() {
            obj.insert(keyword.into(), Value::Bool(false));
        }
    }
    v
}

/// Whether an applicator under `schema` declares a property (or a property
/// pattern) that `root`'s own `properties` doesn't. A `$ref` into the
/// root's `$defs` is followed; any other `$ref`, or one nested past a
/// sane depth, counts as declaring more, since what it admits can't be
/// seen from here.
fn branches_declare_more(
    root: &serde_json::Map<String, Value>,
    schema: &serde_json::Map<String, Value>,
    depth: usize,
) -> bool {
    const MAX_DEPTH: usize = 16;
    let declared_by_root = |name: &String| {
        root.get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key(name))
    };
    let declares_more = |branch: &Value| -> bool {
        let Some(branch) = branch.as_object() else {
            return false;
        };
        if depth >= MAX_DEPTH || branch.contains_key("patternProperties") {
            return true;
        }
        let own = branch
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| p.keys().any(|name| !declared_by_root(name)));
        own || branches_declare_more(root, branch, depth + 1)
    };
    if let Some(reference) = schema.get("$ref") {
        let target = reference
            .as_str()
            .and_then(|r| r.strip_prefix("#/$defs/"))
            .and_then(|name| root.get("$defs")?.get(name));
        match target {
            Some(target) if declares_more(target) => return true,
            Some(_) => {}
            None => return true,
        }
    }
    ["allOf", "anyOf", "oneOf"]
        .iter()
        .filter_map(|k| schema.get(*k)?.as_array())
        .flatten()
        // `if` only tests the instance; a field it names is admitted by
        // whatever declares it, so it doesn't count here.
        .chain(["then", "else"].iter().filter_map(|k| schema.get(*k)))
        .chain(
            schema
                .get("dependentSchemas")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|m| m.values()),
        )
        .any(declares_more)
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
/// required but forbidden as unknown: a tool no call could satisfy.) `required` is the union of both lists. The macro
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::decode_prompt_arguments;

    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Mode {
        Quick,
        Deep,
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Window {
        from: u32,
        to: u32,
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Review {
        path: String,
        depth: u8,
        strict: bool,
        ratio: Option<f64>,
        mode: Mode,
        lines: Option<Window>,
        tags: Option<Vec<String>>,
        note: Option<String>,
    }

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// Every argument arrives as a string, and each reads as its field's type.
    #[test]
    fn a_prompt_argument_reads_as_the_type_of_its_field() {
        let review: Review = decode_prompt_arguments(args(&[
            ("path", "007"),
            ("depth", "3"),
            ("strict", "true"),
            ("ratio", "0.5"),
            ("mode", "deep"),
            ("lines", r#"{"from": 1, "to": 9}"#),
            ("tags", r#"["a", "b"]"#),
        ]))
        .unwrap();
        assert_eq!(
            review,
            Review {
                path: "007".into(),
                depth: 3,
                strict: true,
                ratio: Some(0.5),
                mode: Mode::Deep,
                lines: Some(Window { from: 1, to: 9 }),
                tags: Some(vec!["a".into(), "b".into()]),
                note: None,
            }
        );
        let quick: Review = decode_prompt_arguments(args(&[
            ("path", "p"),
            ("depth", "0"),
            ("strict", "false"),
            ("mode", "quick"),
        ]))
        .unwrap();
        assert_eq!(quick.mode, Mode::Quick);
    }

    /// A value that isn't its field's type is refused, naming the field.
    #[test]
    fn a_bad_argument_names_its_field() {
        let err = decode_prompt_arguments::<Review>(args(&[
            ("path", "p"),
            ("depth", "deep"),
            ("strict", "true"),
            ("mode", "quick"),
        ]))
        .unwrap_err();
        assert!(err.contains("depth"), "{err}");
        let err = decode_prompt_arguments::<Review>(args(&[
            ("path", "p"),
            ("depth", "1"),
            ("strict", "true"),
            ("mode", "sideways"),
        ]))
        .unwrap_err();
        assert!(err.contains("mode"), "{err}");
    }

    /// The keyword `close_object_schema` picks for a root with these extra
    /// keywords beside `properties: { name, phone, email }`.
    fn closing_keyword(extra: serde_json::Value) -> &'static str {
        let mut schema = serde_json::json!({
            "type": "object",
            "properties": { "name": {}, "phone": {}, "email": {} },
        });
        schema
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let closed = super::close_object_schema(schema);
        match (
            closed.get("additionalProperties"),
            closed.get("unevaluatedProperties"),
        ) {
            (Some(_), None) => "additionalProperties",
            (None, Some(_)) => "unevaluatedProperties",
            other => panic!("closed with {other:?}"),
        }
    }

    #[test]
    fn branches_that_only_constrain_the_roots_fields_keep_additional_properties() {
        for extra in [
            serde_json::json!({}),
            serde_json::json!({
                "allOf": [{ "anyOf": [{ "required": ["phone"] }, { "required": ["email"] }] }],
                "if": { "properties": { "kind": { "const": "x" } } },
                "then": { "required": ["phone"] },
                "else": { "required": ["email"] },
            }),
            serde_json::json!({
                "$defs": { "contact": { "properties": { "phone": {} } } },
                "oneOf": [{ "$ref": "#/$defs/contact" }],
            }),
        ] {
            assert_eq!(
                closing_keyword(extra.clone()),
                "additionalProperties",
                "{extra}"
            );
        }
    }

    #[test]
    fn a_branch_declaring_its_own_field_switches_to_unevaluated_properties() {
        for extra in [
            serde_json::json!({ "oneOf": [{ "properties": { "steps": {} } }] }),
            serde_json::json!({ "allOf": [{ "anyOf": [{ "properties": { "steps": {} } }] }] }),
            serde_json::json!({ "then": { "patternProperties": { "^x-": {} } } }),
            serde_json::json!({ "dependentSchemas": { "name": { "properties": { "nick": {} } } } }),
            serde_json::json!({
                "$defs": { "walk": { "properties": { "steps": {} } } },
                "anyOf": [{ "$ref": "#/$defs/walk" }],
            }),
            serde_json::json!({ "$ref": "https://example.com/elsewhere.json" }),
        ] {
            assert_eq!(
                closing_keyword(extra.clone()),
                "unevaluatedProperties",
                "{extra}"
            );
        }
    }
}
