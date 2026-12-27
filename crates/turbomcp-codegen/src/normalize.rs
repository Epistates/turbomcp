//! Schema normalization passes, applied in order by [`run`] before typify runs:
//!
//! 1. [`flatten_all_of`] – typify cannot merge the task result intersections.
//! 2. [`open_embedded_schemas`] – keep tool/elicitation schemas open.
//! 3. [`open_meta_objects`] – keep `_meta` shapes open.
//! 4. [`allow_boolean_subschemas`] – `properties: {"x": true}` is legal.
//! 5. [`pin_string_consts`] – make discriminators discriminate.
//! 6. [`pin_integer_consts`] – an error struct accepts only its own code.
//! 7. [`open_optional_objects`] – keep `{}` distinct from absent.
//! 8. [`open_results`] – a result or catalogue item keeps unknown keys.
//! 9. [`default_result_type`] – absent `resultType` means `"complete"`.
//! 10. [`default_cache_hints`] – absent `ttlMs`/`cacheScope` are defaulted.
//! 11. [`widen_elicit_numbers`] – a submitted form value may be a float.
//! 12. [`drop_undiscriminated_unions`] – no type that decodes as everything.
//!
//! Each pass exists because typify silently lost a schema fact the rest of the
//! crate depends on; the pass docs say which one. Each returns how many places
//! it changed, and the test over the vendored schemas pins those counts: a
//! schema update that moves a pass off its target fails there instead of
//! silently changing the generated types.
//!
//! ## `allOf` flattening
//!
//! typify panics on `2025-11-25/schema.json` with
//! `assertion failed: merged_schema.metadata.is_none()`: its `allOf`-merge path
//! rejects metadata that survives the merge, and the MCP task result types
//! (`CancelTaskResult`, `GetTaskResult`, `TaskStatusNotificationParams`) are
//! `allOf[Base, Task]` where the `Task` `$ref` target carries a `description`.
//!
//! Specialized pre-pass: flatten supported `allOf` intersection into a single inline object —
//! resolve each member (`$ref` → its definition, or inline subschema), drop
//! metadata at the merge site, and union `properties`/`required`/`type`/
//! unrestricted `additionalProperties`. Unsupported intersections fail generation
//! instead of dropping constraints. Typify never reaches the
//! offending merge path.

use serde_json::{Map, Value};

const METADATA_KEYS: [&str; 3] = ["description", "title", "default"];

/// How many places each pass changed in one schema.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub all_of_flattened: usize,
    pub embedded_schemas_opened: usize,
    pub meta_objects_opened: usize,
    pub boolean_subschemas_allowed: usize,
    pub string_consts_pinned: usize,
    pub integer_consts_pinned: usize,
    pub optional_objects_opened: usize,
    pub results_opened: usize,
    pub result_types_defaulted: usize,
    pub cache_hints_defaulted: usize,
    pub elicit_numbers_widened: usize,
    pub batches_dropped: usize,
    pub unions_dropped: Vec<String>,
}

/// Every pass, in the order the module docs list them.
pub fn run(schema: &mut Value) -> Result<Report, String> {
    Ok(Report {
        all_of_flattened: flatten_all_of(schema)?,
        embedded_schemas_opened: open_embedded_schemas(schema),
        meta_objects_opened: open_meta_objects(schema),
        boolean_subschemas_allowed: allow_boolean_subschemas(schema),
        // After `open_embedded_schemas`, which keys off the `const: "object"` pin.
        string_consts_pinned: pin_string_consts(schema),
        // After `flatten_all_of`, which merges the refined codes into one node.
        integer_consts_pinned: pin_integer_consts(schema),
        optional_objects_opened: open_optional_objects(schema),
        results_opened: open_results(schema),
        result_types_defaulted: default_result_type(schema),
        cache_hints_defaulted: default_cache_hints(schema),
        elicit_numbers_widened: widen_elicit_numbers(schema),
        batches_dropped: drop_batches(schema),
        // Last: the reference check must see every rewrite that removed a `$ref`.
        unions_dropped: drop_undiscriminated_unions(schema)?,
    })
}

/// Flatten every `allOf` in `schema`, in place. `$ref`s are resolved against a
/// snapshot of the schema's `$defs`/`definitions` taken before mutation.
pub fn flatten_all_of(schema: &mut Value) -> Result<usize, String> {
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .cloned()
        .unwrap_or(Value::Null);
    // Transactional: an unsupported intersection leaves the input untouched.
    let mut candidate = schema.clone();
    let mut flattened = 0;
    walk(&mut candidate, &defs, 0, &mut flattened)?;
    *schema = candidate;
    Ok(flattened)
}

fn walk(value: &mut Value, defs: &Value, depth: usize, hits: &mut usize) -> Result<(), String> {
    if depth > 128 {
        return Err("schema intersection recursion limit exceeded".into());
    }
    match value {
        Value::Object(map) => {
            if map.contains_key("allOf") {
                flatten_node(map, defs, depth + 1)?;
                *hits += 1;
            }
            for child in map.values_mut() {
                walk(child, defs, depth + 1, hits)?;
            }
        }
        Value::Array(items) => {
            for child in items {
                walk(child, defs, depth + 1, hits)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn flatten_node(node: &mut Map<String, Value>, defs: &Value, depth: usize) -> Result<(), String> {
    if depth > 128 {
        return Err("cyclic or excessively deep allOf reference".into());
    }
    let Some(Value::Array(members)) = node.remove("allOf") else {
        return Err("allOf must be an array".into());
    };
    if members.is_empty() {
        return Err("allOf must not be empty".into());
    }
    let mut merged = Map::new();
    for member in members {
        let mut resolved = match member.get("$ref").and_then(Value::as_str) {
            Some(reference) => {
                if member.as_object().is_none_or(|m| m.len() != 1) {
                    return Err(
                        "allOf reference siblings require explicit intersection support".into(),
                    );
                }
                let name = reference
                    .strip_prefix("#/$defs/")
                    .or_else(|| reference.strip_prefix("#/definitions/"))
                    .ok_or("only local definition references can be flattened")?;
                let name = name.replace("~1", "/").replace("~0", "~");
                defs.get(&name)
                    .cloned()
                    .ok_or_else(|| format!("unresolved allOf reference: {reference}"))?
            }
            None => member,
        };
        let obj = resolved
            .as_object_mut()
            .ok_or("only object schemas can be flattened")?;
        if obj.contains_key("allOf") {
            flatten_node(obj, defs, depth + 1)?;
        }
        merge_object_into(&mut merged, obj)?;
    }
    // Parent constraints are part of the intersection, too.
    merge_object_into(&mut merged, node)?;
    for key in METADATA_KEYS {
        if let Some(value) = node.get(key) {
            merged.insert(key.into(), value.clone());
        }
    }
    *node = merged;
    Ok(())
}

fn merge_object_into(
    target: &mut Map<String, Value>,
    src: &Map<String, Value>,
) -> Result<(), String> {
    for (key, value) in src {
        match key.as_str() {
            "description" | "title" | "default" => {}
            "type" if value == "object" => {
                target.insert(key.clone(), value.clone());
            }
            "properties" => {
                let props = value.as_object().ok_or("properties must be an object")?;
                let dest = target
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .unwrap();
                for (name, schema) in props {
                    let combined = match dest.get(name) {
                        Some(prior) if prior != schema => intersect_property(prior, schema)
                            .ok_or_else(|| {
                                format!("unsupported intersection of property {name}")
                            })?,
                        _ => schema.clone(),
                    };
                    dest.insert(name.clone(), combined);
                }
            }
            "required" => {
                let items = value.as_array().ok_or("required must be an array")?;
                let dest = target
                    .entry(key.clone())
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .unwrap();
                for item in items {
                    if !item.is_string() {
                        return Err("required entries must be strings".into());
                    }
                    if !dest.contains(item) {
                        dest.push(item.clone());
                    }
                }
            }
            "additionalProperties"
                if value == &Value::Bool(true) || value.as_object().is_some_and(Map::is_empty) =>
            {
                target.entry(key.clone()).or_insert_with(|| value.clone());
            }
            _ => return Err(format!("unsupported allOf keyword or constraint: {key}")),
        }
    }
    Ok(())
}

// A schema containing a superset of another's identical constraints is their
// intersection. Annotations do not constrain instances. This covers the
// frozen error schema's integer code refined by `const`, without generalizing
// to conflicting bounds, enums, closed objects, or arbitrary intersections.
fn intersect_property(a: &Value, b: &Value) -> Option<Value> {
    fn constraints(value: &Value) -> Option<Map<String, Value>> {
        let mut map = value.as_object()?.clone();
        for key in METADATA_KEYS {
            map.remove(key);
        }
        Some(map)
    }
    let left = constraints(a)?;
    let right = constraints(b)?;
    if left
        .iter()
        .all(|(key, value)| right.get(key) == Some(value))
    {
        Some(b.clone())
    } else if right
        .iter()
        .all(|(key, value)| left.get(key) == Some(value))
    {
        Some(a.clone())
    } else {
        None
    }
}

/// Open every "schema-of-schema" node so typify keeps arbitrary JSON Schema
/// keywords instead of dropping them.
///
/// `Tool.inputSchema`/`outputSchema` describe a *nested* JSON Schema. The
/// `2025-11-25` schema models them with fixed `properties` (`$schema`,
/// `properties`, `required`, `type`) and **no** `additionalProperties`, so
/// typify emits a CLOSED struct — serializing a tool schema then silently drops
/// every other keyword (`$defs`, `additionalProperties`, `oneOf`, `if`/`then`,
/// …). That corrupts any tool whose argument schema uses them: a nested-type
/// argument advertises a `$ref` into a `$defs` that was dropped (a dangling
/// reference). The `draft` schema fixed this by adding `"additionalProperties":
/// {}`, which typify turns into a flattened `extra` catch-all. Backport that to
/// every version: inject `additionalProperties: {}` into any object node whose
/// `properties` pin a `type` field to `{const: "object"}` — the distinctive
/// shape of an embedded JSON Schema — and that doesn't already set
/// `additionalProperties`.
pub fn open_embedded_schemas(schema: &mut Value) -> usize {
    let mut opened = 0;
    walk(schema, &mut opened);
    return opened;

    fn walk(value: &mut Value, opened: &mut usize) {
        match value {
            Value::Object(map) => {
                if is_embedded_schema(map) && !map.contains_key("additionalProperties") {
                    map.insert("additionalProperties".into(), Value::Object(Map::new()));
                    *opened += 1;
                }
                for child in map.values_mut() {
                    walk(child, opened);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, opened);
                }
            }
            _ => {}
        }
    }
}

/// A node describing an embedded JSON Schema: `type: "object"` whose
/// `properties` pin a nested `type` field to `{const: "object"}`, as
/// `inputSchema`/`outputSchema`/`requestedSchema` do.
///
/// The `const: "object"` pin is the whole discriminator (requiring `$schema`
/// missed `2025-06-18`). Across all three schemas this predicate matches
/// exactly the three schema-of-schema nodes and nothing else: a content block
/// pins its `type` to `"text"`/`"image"`/…, never to `"object"`.
fn is_embedded_schema(map: &Map<String, Value>) -> bool {
    if map.get("type").and_then(Value::as_str) != Some("object") {
        return false;
    }
    let Some(props) = map.get("properties").and_then(Value::as_object) else {
        return false;
    };
    props
        .get("type")
        .and_then(Value::as_object)
        .and_then(|t| t.get("const"))
        .and_then(Value::as_str)
        == Some("object")
}

/// Open every `_meta` object definition so typify keeps arbitrary keys.
///
/// `_meta` is an open map by spec — `MetaObject` carries arbitrary
/// reverse-DNS-namespaced keys, and the specialized shapes (e.g.
/// `RequestMetaObject`) extend it with *reserved* keys while keeping the map
/// open. The set of specialized shapes moves with the spec, so they are
/// discovered from the schema rather than listed here. JSON Schema treats a `properties`-only object as
/// open, but typify emits a CLOSED struct for it, so round-tripping a message
/// through the typed structs would silently drop every non-reserved `_meta`
/// key (trace context, user metadata). Inject `additionalProperties: {}` into
/// every definition referenced by a `_meta` property so typify emits a
/// flattened `extra` catch-all map, mirroring `open_embedded_schemas`.
pub fn open_meta_objects(schema: &mut Value) -> usize {
    let mut targets: Vec<String> = Vec::new();
    collect_meta_refs(schema, &mut targets);

    let Some(defs) = schema
        .get_mut(defs_key(schema))
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    let mut opened = 0;
    for name in targets {
        if let Some(Value::Object(def)) = defs.get_mut(&name)
            && def.get("type").and_then(Value::as_str) == Some("object")
            && def.contains_key("properties")
            && !def.contains_key("additionalProperties")
        {
            def.insert("additionalProperties".into(), Value::Object(Map::new()));
            opened += 1;
        }
    }
    return opened;

    /// Collect the local `$ref` targets of every property named `_meta`.
    fn collect_meta_refs(value: &Value, targets: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::Object(props)) = map.get("properties")
                    && let Some(meta) = props.get("_meta")
                    && let Some(reference) = meta.get("$ref").and_then(Value::as_str)
                    && let Some(name) = reference.rsplit('/').next()
                    && !targets.iter().any(|t| t == name)
                {
                    targets.push(name.to_owned());
                }
                for child in map.values() {
                    collect_meta_refs(child, targets);
                }
            }
            Value::Array(items) => {
                for child in items {
                    collect_meta_refs(child, targets);
                }
            }
            _ => {}
        }
    }
}

/// Name of the open-object definition every presence marker is pointed at.
/// `2026-07-28` ships one under this name; the older revisions get one
/// synthesized with the same meaning.
const OPEN_OBJECT: &str = "JSONObject";

fn defs_key(schema: &Value) -> &'static str {
    if schema.get("$defs").is_some() {
        "$defs"
    } else {
        "definitions"
    }
}

/// Turn every string `const` into a one-value `enum`.
///
/// typify ignores `const` and emits a plain `String`, so the discriminator of
/// every tagged shape (`type: "audio"`, `method: "ping"`, `mode: "url"`) stops
/// constraining anything. The unions over those shapes are `untagged`, so serde
/// picks the first variant whose fields fit: an audio block has the same fields
/// as an image block and decodes as one, and every request after `initialize`
/// decodes as `PingRequest`. A one-value `enum` becomes a one-variant Rust enum,
/// which makes each variant match exactly its own tag.
///
/// The `type: {const: "object"}` pin of an embedded JSON Schema is left alone:
/// it is not a discriminator, [`open_embedded_schemas`] keys off it, and a tool
/// schema is user data that decoding should not start rejecting.
pub fn pin_string_consts(schema: &mut Value) -> usize {
    pin_consts(schema, "string", &|pinned| {
        pinned.as_str().is_some_and(|s| s != "object")
    })
}

/// Turn every integer `const` into a one-value `enum`.
///
/// The same loss as [`pin_string_consts`], for the JSON-RPC error codes:
/// `InvalidParamsError.code` is `const: -32602`, but typify emitted `i64`, so
/// the struct decoded any error as an invalid-params error. A one-value integer
/// `enum` becomes a newtype whose `Deserialize` and `TryFrom<i64>` accept only
/// that code.
pub fn pin_integer_consts(schema: &mut Value) -> usize {
    pin_consts(schema, "integer", &|pinned| pinned.is_i64())
}

fn pin_consts(schema: &mut Value, ty: &str, pin: &dyn Fn(&Value) -> bool) -> usize {
    let mut pinned = 0;
    walk(schema, ty, pin, &mut pinned);
    return pinned;

    fn walk(value: &mut Value, ty: &str, pin: &dyn Fn(&Value) -> bool, pinned: &mut usize) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some(ty)
                    && map.get("const").is_some_and(pin)
                    && let Some(value) = map.remove("const")
                {
                    map.insert("enum".into(), Value::Array(vec![value]));
                    *pinned += 1;
                }
                for child in map.values_mut() {
                    walk(child, ty, pin, pinned);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, ty, pin, pinned);
                }
            }
            _ => {}
        }
    }
}

/// Make `{}` distinguishable from absent for every optional open object.
///
/// A capability sub-object such as `elicitation.url` or `sampling.tools` is a
/// presence marker: an open object whose only information is that it exists.
/// typify renders an inline open object as a `Map` that is skipped when empty,
/// so `{"elicitation":{"url":{}}}` re-serializes as `{"elicitation":{}}` and an
/// empty `structuredContent` disappears. Pointed at a named definition instead,
/// the same property becomes `Option<JsonObject>`, which keeps the difference.
///
/// This also replaces `2026-07-28`'s `JSONValue`, which admits only strings,
/// integers and booleans, with an unconstrained schema. Extension settings,
/// `experimental` capabilities and sampling `metadata` are arbitrary JSON; a
/// float or a `null` in any of them made the typed decode fail.
pub fn open_optional_objects(schema: &mut Value) -> usize {
    let key = defs_key(schema);
    let pointer = format!("#/{key}/{OPEN_OBJECT}");
    let mut rewritten = 0usize;
    walk(schema, &pointer, &mut rewritten);

    let Some(defs) = schema.get_mut(key).and_then(Value::as_object_mut) else {
        return rewritten;
    };
    if defs.contains_key("JSONValue") {
        defs.insert(
            "JSONValue".into(),
            serde_json::json!({ "description": "Any JSON value." }),
        );
    }
    if rewritten > 0 || defs.contains_key(OPEN_OBJECT) {
        defs.insert(
            OPEN_OBJECT.into(),
            serde_json::json!({
                "description": "An arbitrary JSON object.",
                "type": "object",
                "additionalProperties": {}
            }),
        );
    }
    return rewritten;

    fn walk(value: &mut Value, pointer: &str, rewritten: &mut usize) {
        match value {
            Value::Object(map) => {
                let required: Vec<String> = map
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|r| {
                        r.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(Value::Object(props)) = map.get_mut("properties") {
                    for (name, prop) in props.iter_mut() {
                        if name != "_meta" && !required.contains(name) && is_presence_marker(prop) {
                            let mut replacement = Map::new();
                            replacement.insert("$ref".into(), Value::String(pointer.to_owned()));
                            if let Some(description) = prop.get("description") {
                                replacement.insert("description".into(), description.clone());
                            }
                            *prop = Value::Object(replacement);
                            *rewritten += 1;
                        }
                    }
                }
                for child in map.values_mut() {
                    walk(child, pointer, rewritten);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, pointer, rewritten);
                }
            }
            _ => {}
        }
    }

    /// `{"type":"object"}` with no declared properties and nothing constraining
    /// the rest: the shape of a presence marker or of an arbitrary JSON object.
    fn is_presence_marker(schema: &Value) -> bool {
        let Some(map) = schema.as_object() else {
            return false;
        };
        let open_rest = match map.get("additionalProperties") {
            None | Some(Value::Bool(true)) => true,
            Some(Value::Object(inner)) => inner.is_empty(),
            Some(_) => false,
        };
        let no_properties = match map.get("properties") {
            None => true,
            Some(Value::Object(props)) => props.is_empty(),
            Some(_) => false,
        };
        map.get("type").and_then(Value::as_str) == Some("object")
            && open_rest
            && no_properties
            && map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "type" | "properties" | "additionalProperties" | "description" | "title"
                )
            })
    }
}

/// The items a gateway relays whole, beside the results: the catalogue's,
/// and a client's roots.
const OPEN_ITEMS: [&str; 6] = [
    "Tool",
    "Resource",
    "ResourceTemplate",
    "Prompt",
    "Implementation",
    "Root",
];

/// Keep the keys a result or catalogue item carries beyond what the schema
/// declares.
///
/// `schema.ts` declares `interface Result { _meta?; [key: string]: unknown }`,
/// inherited by every `*Result`, and a JSON Schema object without
/// `additionalProperties` is open; the generated `schema.json` does not say so,
/// and typify made each one a closed struct. A gateway re-serving an upstream
/// through the typed client dropped every vendor or extension key at the top
/// level of a result, a tool or a resource. Open, each gets a flattened
/// `extra` map.
pub fn open_results(schema: &mut Value) -> usize {
    let key = defs_key(schema);
    let Some(defs) = schema.get_mut(key).and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut opened = 0;
    for (name, def) in defs.iter_mut() {
        let wanted = name.ends_with("Result") || OPEN_ITEMS.contains(&name.as_str());
        if let Value::Object(def) = def
            && wanted
            && def.get("type").and_then(Value::as_str) == Some("object")
            && !def.contains_key("additionalProperties")
        {
            def.insert("additionalProperties".into(), Value::Object(Map::new()));
            opened += 1;
        }
    }
    opened
}

/// Let the `properties` of an embedded JSON Schema hold any subschema.
///
/// JSON Schema 2020-12 allows a boolean subschema, and schemars emits `true` for
/// a `serde_json::Value` field (rmcp does the same). The `2025-06-18` and
/// `2025-11-25` schemas type each property schema as an object, so one `true`
/// failed the typed parse of the whole tool: the server fell back to a bare
/// `{"type":"object"}` and a client's `tools/list` failed outright.
pub fn allow_boolean_subschemas(schema: &mut Value) -> usize {
    let mut allowed = 0;
    match schema {
        Value::Object(map) => {
            if is_embedded_schema(map)
                && let Some(Value::Object(nested)) = map
                    .get_mut("properties")
                    .and_then(|p| p.get_mut("properties"))
                && nested
                    .get("additionalProperties")
                    .is_some_and(|rest| rest.as_object().is_none_or(|r| !r.is_empty()))
            {
                nested.insert("additionalProperties".into(), Value::Object(Map::new()));
                allowed += 1;
            }
            for child in map.values_mut() {
                allowed += allow_boolean_subschemas(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                allowed += allow_boolean_subschemas(child);
            }
        }
        _ => {}
    }
    allowed
}

/// Make `resultType` discriminate, and default it where it may be absent.
///
/// `2026-07-28` makes `resultType` required on the wire but says "clients
/// **MUST** treat an absent `resultType` as `"complete"`" for servers on earlier
/// revisions. Required in the schema, typify made its absence a decode error.
///
/// The schema types `resultType` as an open string everywhere, including on
/// `InputRequiredResult`, which the MRTR prose defines as the result whose
/// `resultType` is `"input_required"`. Unpinned, the untagged
/// `anyOf[InputRequiredResult, CallToolResult]` in every `*ResultResponse`
/// matched `InputRequiredResult` first (all its other fields are optional) and
/// dropped the real result. Pinned, it is required and exact, so a complete
/// result falls through to the type that can hold it.
pub fn default_result_type(schema: &mut Value) -> usize {
    let key = defs_key(schema);
    if let Some(prop) = schema
        .get_mut(key)
        .and_then(|defs| defs.get_mut("InputRequiredResult"))
        .and_then(|def| def.get_mut("properties"))
        .and_then(|props| props.get_mut("resultType"))
        .and_then(Value::as_object_mut)
    {
        prop.insert("enum".into(), serde_json::json!(["input_required"]));
    }
    return walk(schema);

    fn walk(schema: &mut Value) -> usize {
        let mut defaulted = 0;
        match schema {
            Value::Object(map) => {
                let defaultable = map
                    .get("properties")
                    .and_then(|p| p.get("resultType"))
                    .is_some_and(|r| r.get("enum").is_none());
                if defaultable {
                    if let Some(Value::Array(required)) = map.get_mut("required") {
                        required.retain(|r| r != "resultType");
                    }
                    if let Some(Value::Object(prop)) = map
                        .get_mut("properties")
                        .and_then(|p| p.get_mut("resultType"))
                    {
                        prop.insert("default".into(), Value::String("complete".into()));
                    }
                    defaulted += 1;
                }
                for child in map.values_mut() {
                    defaulted += walk(child);
                }
            }
            Value::Array(items) => {
                for child in items {
                    defaulted += walk(child);
                }
            }
            _ => {}
        }
        defaulted
    }
}

/// Default absent caching hints instead of refusing the result.
///
/// `2026-07-28` requires `ttlMs` and `cacheScope` of servers but tells clients
/// "If `ttlMs` is absent, clients **SHOULD** assume a default of `0`
/// (immediately stale) … This should only occur in older server versions."
/// Required in the schema, typify made every such result a decode error (one
/// of the schema's own examples omits both). `cacheScope` gets `"private"`: the
/// reading that never shares a response across authorization contexts.
pub fn default_cache_hints(schema: &mut Value) -> usize {
    let mut defaulted = 0;
    match schema {
        Value::Object(map) => {
            let hinted = map
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key("ttlMs") && p.contains_key("cacheScope"));
            if hinted {
                if let Some(Value::Array(required)) = map.get_mut("required") {
                    required.retain(|r| r != "ttlMs" && r != "cacheScope");
                }
                if let Some(Value::Object(props)) = map.get_mut("properties") {
                    for (name, default) in
                        [("ttlMs", json_zero()), ("cacheScope", "private".into())]
                    {
                        if let Some(Value::Object(prop)) = props.get_mut(name) {
                            prop.insert("default".into(), default);
                        }
                    }
                }
                defaulted += 1;
            }
            for child in map.values_mut() {
                defaulted += default_cache_hints(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                defaulted += default_cache_hints(child);
            }
        }
        _ => {}
    }
    return defaulted;

    fn json_zero() -> Value {
        Value::Number(0.into())
    }
}

/// Let a submitted form value be any number, not only an integer.
///
/// `schema.ts` types `ElicitResult.content` values as `string | number |
/// boolean | string[]`, but the generated `schema.json` says `integer`, so the
/// Rust value enum could not hold `3.5` for a `type: "number"` field the server
/// itself asked for. `integer` stays ahead of `number`, so `30` still decodes
/// as an integer and re-encodes as `30`, not `30.0`.
pub fn widen_elicit_numbers(schema: &mut Value) -> usize {
    let key = defs_key(schema);
    let Some(values) = schema
        .get_mut(key)
        .and_then(|defs| defs.get_mut("ElicitResult"))
        .and_then(|def| def.pointer_mut("/properties/content/additionalProperties"))
    else {
        return 0;
    };
    return walk(values);

    fn walk(value: &mut Value) -> usize {
        let mut widened = 0;
        match value {
            Value::Object(map) => {
                if let Some(Value::Array(types)) = map.get_mut("type")
                    && let Some(at) = types.iter().position(|t| t == "integer")
                    && !types.iter().any(|t| t == "number")
                {
                    types.insert(at + 1, Value::String("number".into()));
                    widened += 1;
                }
                for child in map.values_mut() {
                    widened += walk(child);
                }
            }
            Value::Array(items) => {
                for child in items {
                    widened += walk(child);
                }
            }
            _ => {}
        }
        widened
    }
}

/// Remove JSON-RPC batches: the batch definitions `2025-03-26` added (and
/// `2025-06-18` removed) and the array members of `JSONRPCMessage` that
/// stood for them. A batch is an envelope around messages, and envelopes are
/// `turbomcp-core`'s and the transports' to handle. Left in, the message
/// union has members typify can't tell apart. Returns how many were removed.
pub fn drop_batches(schema: &mut Value) -> usize {
    let key = defs_key(schema);
    let Some(defs) = schema.get_mut(key).and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut dropped = 0;
    for name in ["JSONRPCBatchRequest", "JSONRPCBatchResponse"] {
        if defs.remove(name).is_some() {
            dropped += 1;
        }
    }
    if let Some(Value::Array(members)) = defs
        .get_mut("JSONRPCMessage")
        .and_then(|message| message.get_mut("anyOf"))
    {
        let before = members.len();
        members.retain(|member| member.get("type").and_then(Value::as_str) != Some("array"));
        dropped += before - members.len();
    }
    dropped
}

/// Unions no instance can be decoded into honestly.
///
/// typify renders an `anyOf` whose members it cannot tell apart as a struct of
/// flattened `Option`s, one per member, and every member that fits is filled:
/// `{"type":"string","enum":["a"]}` decodes as `PrimitiveSchemaDefinition` with
/// three members set and re-encodes with `type` written three times. The result
/// unions have no discriminator at all (which result a response holds follows
/// from the request's method), so `2025-06-18`'s untagged `ServerResult` decoded
/// everything as its first member, the open `Result`. Their members stay; only
/// the union is removed. A definition with one of these names that is not an
/// `anyOf` (`2025-06-18`'s `EnumSchema` is a plain object) is kept.
const UNDISCRIMINATED: [&str; 5] = [
    "ClientResult",
    "ServerResult",
    "PrimitiveSchemaDefinition",
    "EnumSchema",
    "MultiSelectEnumSchema",
];

/// Remove the [`UNDISCRIMINATED`] unions, refusing if anything still refers to
/// one: a schema that starts using one needs a decision, not a dangling `$ref`.
pub fn drop_undiscriminated_unions(schema: &mut Value) -> Result<Vec<String>, String> {
    let key = defs_key(schema);
    let Some(defs) = schema.get_mut(key).and_then(Value::as_object_mut) else {
        return Ok(Vec::new());
    };
    let mut dropped = Vec::new();
    for name in UNDISCRIMINATED {
        if defs.get(name).is_some_and(|def| def.get("anyOf").is_some()) {
            defs.remove(name);
            dropped.push(name.to_owned());
        }
    }
    let mut refs = Vec::new();
    collect_refs(schema, &mut refs);
    for name in &dropped {
        let pointer = format!("#/{key}/{name}");
        if refs.contains(&pointer.as_str()) {
            return Err(format!(
                "{name} is an undiscriminated union, but the schema still refers to it"
            ));
        }
    }
    return Ok(dropped);

    fn collect_refs<'a>(value: &'a Value, refs: &mut Vec<&'a str>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(target)) = map.get("$ref") {
                    refs.push(target);
                }
                for child in map.values() {
                    collect_refs(child, refs);
                }
            }
            Value::Array(items) => {
                for child in items {
                    collect_refs(child, refs);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cache_hints_default_rather_than_being_required() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "ttlMs": { "type": "integer" },
                "cacheScope": { "$ref": "#/$defs/CacheScope" },
                "tools": { "type": "array" }
            },
            "required": ["cacheScope", "tools", "ttlMs"]
        });
        default_cache_hints(&mut schema);
        assert_eq!(schema["required"], json!(["tools"]));
        assert_eq!(schema["properties"]["ttlMs"]["default"], json!(0));
        assert_eq!(
            schema["properties"]["cacheScope"]["default"],
            json!("private")
        );
    }

    #[test]
    fn string_consts_become_one_value_enums_except_the_embedded_schema_pin() {
        let mut schema = json!({
            "$defs": {
                "AudioContent": {
                    "type": "object",
                    "properties": {
                        "type": { "const": "audio", "type": "string" },
                        // A property *named* `const` is not the keyword.
                        "const": { "description": "x", "type": "string" }
                    }
                },
                "Tool": {
                    "type": "object",
                    "properties": {
                        "inputSchema": {
                            "type": "object",
                            "properties": { "type": { "const": "object", "type": "string" } }
                        }
                    }
                },
                "Code": { "const": -32042, "type": "integer" }
            }
        });
        pin_string_consts(&mut schema);
        let audio = &schema["$defs"]["AudioContent"]["properties"];
        assert_eq!(
            audio["type"],
            json!({ "enum": ["audio"], "type": "string" })
        );
        assert_eq!(
            audio["const"],
            json!({ "description": "x", "type": "string" })
        );
        assert_eq!(
            schema["$defs"]["Tool"]["properties"]["inputSchema"]["properties"]["type"],
            json!({ "const": "object", "type": "string" })
        );
        assert_eq!(
            schema["$defs"]["Code"],
            json!({ "const": -32042, "type": "integer" })
        );
    }

    #[test]
    fn optional_presence_markers_point_at_a_named_open_object() {
        let mut schema = json!({
            "$defs": {
                "Caps": {
                    "type": "object",
                    "properties": {
                        "url": { "additionalProperties": true, "properties": {}, "type": "object" },
                        "structured": { "additionalProperties": {}, "type": "object", "description": "d" },
                        "input": { "additionalProperties": {}, "type": "object" },
                        "_meta": { "additionalProperties": {}, "type": "object" },
                        "typed": { "additionalProperties": { "type": "string" }, "type": "object" },
                        "shaped": { "properties": { "x": {} }, "type": "object" }
                    },
                    "required": ["input"]
                }
            }
        });
        open_optional_objects(&mut schema);
        let props = &schema["$defs"]["Caps"]["properties"];
        assert_eq!(props["url"], json!({ "$ref": "#/$defs/JSONObject" }));
        assert_eq!(
            props["structured"],
            json!({ "$ref": "#/$defs/JSONObject", "description": "d" })
        );
        assert_eq!(
            props["input"]["type"],
            json!("object"),
            "required stays inline"
        );
        assert_eq!(
            props["_meta"]["type"],
            json!("object"),
            "_meta stays inline"
        );
        assert_eq!(
            props["typed"]["type"],
            json!("object"),
            "a typed map stays inline"
        );
        assert_eq!(
            props["shaped"]["type"],
            json!("object"),
            "a shaped object stays inline"
        );
        assert_eq!(
            schema["$defs"]["JSONObject"],
            json!({ "description": "An arbitrary JSON object.", "type": "object", "additionalProperties": {} })
        );
    }

    #[test]
    fn json_value_becomes_unconstrained() {
        let mut schema = json!({
            "$defs": {
                "JSONObject": { "additionalProperties": { "$ref": "#/$defs/JSONValue" }, "type": "object" },
                "JSONValue": { "anyOf": [ { "type": ["string", "integer", "boolean"] } ] }
            }
        });
        open_optional_objects(&mut schema);
        assert_eq!(
            schema["$defs"]["JSONValue"],
            json!({ "description": "Any JSON value." })
        );
        assert_eq!(
            schema["$defs"]["JSONObject"]["additionalProperties"],
            json!({})
        );
    }

    #[test]
    fn embedded_schema_properties_accept_boolean_subschemas() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "properties": {
                    "additionalProperties": { "additionalProperties": true, "properties": {}, "type": "object" },
                    "type": "object"
                },
                "type": { "const": "object", "type": "string" }
            }
        });
        allow_boolean_subschemas(&mut schema);
        assert_eq!(
            schema["properties"]["properties"]["additionalProperties"],
            json!({})
        );
    }

    #[test]
    fn result_type_defaults_to_complete_except_on_input_required_results() {
        let result = json!({
            "type": "object",
            "properties": { "resultType": { "type": "string" } },
            "required": ["resultType", "tools"]
        });
        let mut schema = json!({
            "$defs": { "ListToolsResult": result.clone(), "InputRequiredResult": result }
        });
        default_result_type(&mut schema);
        let list = &schema["$defs"]["ListToolsResult"];
        assert_eq!(list["required"], json!(["tools"]));
        assert_eq!(
            list["properties"]["resultType"]["default"],
            json!("complete")
        );
        let input = &schema["$defs"]["InputRequiredResult"];
        assert_eq!(input["required"], json!(["resultType", "tools"]));
        assert_eq!(
            input["properties"]["resultType"],
            json!({ "type": "string", "enum": ["input_required"] })
        );
    }

    #[test]
    fn flattens_allof_of_refs_and_drops_member_metadata() {
        let mut schema = json!({
            "$defs": {
                "Base": { "type": "object", "properties": { "a": { "type": "string" } } },
                "Task": {
                    "type": "object",
                    "description": "a task",
                    "properties": { "b": { "type": "number" } },
                    "required": ["b"]
                },
                "Result": {
                    "description": "the result",
                    "allOf": [ { "$ref": "#/$defs/Base" }, { "$ref": "#/$defs/Task" } ]
                }
            }
        });
        flatten_all_of(&mut schema).unwrap();
        let result = &schema["$defs"]["Result"];
        assert!(result.get("allOf").is_none(), "allOf removed");
        // Parent metadata preserved.
        assert_eq!(result["description"], json!("the result"));
        // Member properties merged.
        assert!(result["properties"].get("a").is_some());
        assert!(result["properties"].get("b").is_some());
        assert_eq!(result["required"], json!(["b"]));
        assert_eq!(result["type"], json!("object"));
        // The standalone Task definition keeps its own description.
        assert_eq!(schema["$defs"]["Task"]["description"], json!("a task"));
    }

    #[test]
    fn opens_embedded_schema_nodes() {
        // A `2025-11-25`-style closed inputSchema node gains `additionalProperties`.
        let mut schema = json!({
            "$defs": {
                "Tool": {
                    "type": "object",
                    "properties": {
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "$schema": { "type": "string" },
                                "properties": { "type": "object" },
                                "type": { "const": "object", "type": "string" }
                            }
                        },
                        // A plain object property (no `$schema`, no type-const) is
                        // left closed.
                        "name": { "type": "object", "properties": { "x": { "type": "string" } } }
                    }
                }
            }
        });
        open_embedded_schemas(&mut schema);
        let input = &schema["$defs"]["Tool"]["properties"]["inputSchema"];
        assert_eq!(input["additionalProperties"], json!({}), "opened");
        let name = &schema["$defs"]["Tool"]["properties"]["name"];
        assert!(
            name.get("additionalProperties").is_none(),
            "a non-schema object stays closed"
        );
    }

    #[test]
    fn opens_meta_object_definitions() {
        let mut schema = json!({
            "$defs": {
                "RequestMetaObject": {
                    "type": "object",
                    "properties": {
                        "io.modelcontextprotocol/protocolVersion": { "type": "string" }
                    }
                },
                // Same shape but never referenced from a `_meta` property —
                // must stay closed.
                "NotMeta": {
                    "type": "object",
                    "properties": { "x": { "type": "string" } }
                },
                "SomeResult": {
                    "type": "object",
                    "properties": {
                        "_meta": { "$ref": "#/$defs/RequestMetaObject" },
                        "other": { "$ref": "#/$defs/NotMeta" }
                    }
                }
            }
        });
        open_meta_objects(&mut schema);
        assert_eq!(
            schema["$defs"]["RequestMetaObject"]["additionalProperties"],
            json!({}),
            "meta object opened"
        );
        assert!(
            schema["$defs"]["NotMeta"]
                .get("additionalProperties")
                .is_none(),
            "non-meta object stays closed"
        );
    }

    #[test]
    fn open_embedded_schemas_is_idempotent() {
        // A node that already sets `additionalProperties` (the draft shape) is
        // left untouched.
        let mut schema = json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {
                "$schema": { "type": "string" },
                "type": { "const": "object", "type": "string" }
            }
        });
        open_embedded_schemas(&mut schema);
        assert_eq!(schema["additionalProperties"], json!(true), "unchanged");
    }

    /// `2025-06-18` describes `inputSchema` **without** a `$schema` property.
    /// Requiring one left that revision's tool schemas closed, so typify emitted
    /// a struct with no catch-all and every keyword it doesn't name — `$defs`,
    /// `oneOf`, `additionalProperties` — was dropped on serialization. Any tool
    /// taking a nested type would have advertised a `$ref` into a `$defs` that
    /// no longer existed.
    #[test]
    fn an_embedded_schema_without_a_dollar_schema_property_is_still_opened() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "properties": { "type": "object" },
                "required": { "items": { "type": "string" }, "type": "array" },
                "type": { "const": "object", "type": "string" }
            }
        });
        open_embedded_schemas(&mut schema);
        assert_eq!(schema["additionalProperties"], json!({}));
    }

    /// The `const: "object"` pin is what distinguishes a schema-of-schema node.
    /// A content block pins its `type` to its own tag, and must stay closed —
    /// otherwise every wire struct grows a catch-all and typed round-trips stop
    /// being able to reject unknown fields.
    #[test]
    fn a_tagged_object_that_is_not_a_schema_stays_closed() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "type": { "const": "text", "type": "string" }
            }
        });
        open_embedded_schemas(&mut schema);
        assert!(schema.get("additionalProperties").is_none());
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rejects_unsupported_intersections_transactionally() {
        for schema in [
            json!({"allOf":[{"type":"string"},{"type":"number"}]}),
            json!({"allOf":[{"properties":{"x":{"minimum":5}}},{"properties":{"x":{"maximum":3}}}]}),
            json!({"allOf":[{"additionalProperties":false},{"properties":{"x":{}}}]}),
            json!({"allOf":[{"$ref":"https://example.com/schema"}]}),
            json!({"$defs":{"x":{"allOf":[{"$ref":"#/$defs/x"}]}},"allOf":[{"$ref":"#/$defs/x"}]}),
        ] {
            let mut candidate = schema.clone();
            assert!(flatten_all_of(&mut candidate).is_err());
            assert_eq!(candidate, schema);
        }
    }
}

/// The passes over the schemas the checked-in types are generated from. The
/// inline tests above use hand-written fragments; these pin what each pass
/// actually hits on the real files, so a schema update that renames a target
/// or adds a fourth embedded schema shows up as a count, not a quiet diff.
#[cfg(test)]
mod vendored {
    use super::*;
    use serde_json::json;

    fn normalized(revision: &str) -> (Value, Report) {
        let path = format!(
            "{}/../turbomcp-protocol/tests/fixtures/schema/{revision}/schema.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut schema: Value = serde_json::from_str(&raw).unwrap();
        let report = run(&mut schema).unwrap();
        (schema, report)
    }

    fn def<'a>(schema: &'a Value, name: &str) -> &'a Value {
        &schema[defs_key(schema)][name]
    }

    fn dropped(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn each_pass_hits_what_it_targets_in_2024_11_05() {
        let (_, report) = normalized("2024-11-05");
        assert_eq!(
            report,
            Report {
                all_of_flattened: 0,
                embedded_schemas_opened: 1,
                meta_objects_opened: 0,
                boolean_subschemas_allowed: 1,
                string_consts_pinned: 33,
                integer_consts_pinned: 0,
                optional_objects_opened: 5,
                results_opened: 18,
                result_types_defaulted: 0,
                cache_hints_defaulted: 0,
                elicit_numbers_widened: 0,
                batches_dropped: 0,
                unions_dropped: dropped(&["ClientResult", "ServerResult"]),
            }
        );
    }

    #[test]
    fn each_pass_hits_what_it_targets_in_2025_03_26() {
        let (schema, report) = normalized("2025-03-26");
        assert_eq!(
            report,
            Report {
                all_of_flattened: 0,
                embedded_schemas_opened: 1,
                meta_objects_opened: 0,
                boolean_subschemas_allowed: 1,
                string_consts_pinned: 34,
                integer_consts_pinned: 0,
                optional_objects_opened: 6,
                results_opened: 18,
                result_types_defaulted: 0,
                cache_hints_defaulted: 0,
                elicit_numbers_widened: 0,
                batches_dropped: 4,
                unions_dropped: dropped(&["ClientResult", "ServerResult"]),
            }
        );
        // Two batch definitions and the two array members standing for them.
        assert!(
            def(&schema, "JSONRPCMessage")["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|member| member.get("type") != Some(&json!("array")))
        );
    }

    #[test]
    fn each_pass_hits_what_it_targets_in_2025_06_18() {
        let (schema, report) = normalized("2025-06-18");
        assert_eq!(
            report,
            Report {
                all_of_flattened: 0,
                embedded_schemas_opened: 3,
                meta_objects_opened: 0,
                boolean_subschemas_allowed: 3,
                string_consts_pinned: 39,
                integer_consts_pinned: 0,
                optional_objects_opened: 9,
                results_opened: 19,
                result_types_defaulted: 0,
                cache_hints_defaulted: 0,
                elicit_numbers_widened: 1,
                batches_dropped: 0,
                unions_dropped: dropped(&[
                    "ClientResult",
                    "ServerResult",
                    "PrimitiveSchemaDefinition"
                ]),
            }
        );
        // The plain-object `EnumSchema` of this revision is not a union.
        assert_eq!(def(&schema, "EnumSchema")["type"], "object");
    }

    #[test]
    fn each_pass_hits_what_it_targets_in_2025_11_25() {
        let (schema, report) = normalized("2025-11-25");
        assert_eq!(
            report,
            Report {
                all_of_flattened: 4,
                embedded_schemas_opened: 3,
                meta_objects_opened: 0,
                boolean_subschemas_allowed: 3,
                string_consts_pinned: 87,
                integer_consts_pinned: 1,
                optional_objects_opened: 23,
                results_opened: 21,
                result_types_defaulted: 0,
                cache_hints_defaulted: 0,
                elicit_numbers_widened: 1,
                batches_dropped: 0,
                unions_dropped: dropped(&[
                    "ClientResult",
                    "ServerResult",
                    "PrimitiveSchemaDefinition",
                    "EnumSchema",
                    "MultiSelectEnumSchema",
                ]),
            }
        );
        assert_eq!(
            def(&schema, "URLElicitationRequiredError")["properties"]["error"]["properties"]["code"]
                ["enum"],
            json!([-32042])
        );
    }

    #[test]
    fn each_pass_hits_what_it_targets_in_2026_07_28() {
        let (schema, report) = normalized("2026-07-28");
        assert_eq!(
            report,
            Report {
                all_of_flattened: 3,
                // The other two embedded schemas already carry
                // `additionalProperties: {}` upstream.
                embedded_schemas_opened: 1,
                meta_objects_opened: 4,
                boolean_subschemas_allowed: 1,
                string_consts_pinned: 78,
                // Five JSON-RPC codes and three MCP ones.
                integer_consts_pinned: 8,
                optional_objects_opened: 6,
                results_opened: 22,
                result_types_defaulted: 13,
                cache_hints_defaulted: 7,
                elicit_numbers_widened: 1,
                batches_dropped: 0,
                unions_dropped: dropped(&[
                    "ServerResult",
                    "PrimitiveSchemaDefinition",
                    "EnumSchema",
                    "MultiSelectEnumSchema",
                ]),
            }
        );
        assert_eq!(
            def(&schema, "InputRequiredResult")["properties"]["resultType"]["enum"],
            json!(["input_required"])
        );
        assert_eq!(
            def(&schema, "JSONValue"),
            &json!({ "description": "Any JSON value." })
        );
        assert_eq!(
            def(&schema, "JSONObject")["additionalProperties"],
            json!({})
        );
        // `ClientResult` is `Result` itself in this revision, not a union.
        assert!(def(&schema, "ClientResult").get("anyOf").is_none());
    }

    #[test]
    fn integer_consts_become_one_value_enums() {
        let mut schema = json!({
            "properties": {
                "code": { "type": "integer", "const": -32602 },
                "other": { "type": "integer" },
                "const": { "type": "string" }
            }
        });
        assert_eq!(pin_integer_consts(&mut schema), 1);
        assert_eq!(
            schema["properties"]["code"],
            json!({ "type": "integer", "enum": [-32602] })
        );
        assert_eq!(schema["properties"]["other"], json!({ "type": "integer" }));
    }

    #[test]
    fn elicit_values_keep_integers_ahead_of_numbers() {
        let mut schema = json!({ "$defs": { "ElicitResult": { "properties": { "content": {
            "additionalProperties": { "anyOf": [
                { "type": "array", "items": { "type": "string" } },
                { "type": ["string", "integer", "boolean"] }
            ] }
        } } } } });
        assert_eq!(widen_elicit_numbers(&mut schema), 1);
        assert_eq!(widen_elicit_numbers(&mut schema), 0);
        assert_eq!(
            schema.pointer(
                "/$defs/ElicitResult/properties/content/additionalProperties/anyOf/1/type"
            ),
            Some(&json!(["string", "integer", "number", "boolean"]))
        );
    }

    #[test]
    fn a_dropped_union_that_is_still_referenced_is_refused() {
        let mut schema = json!({ "$defs": {
            "ServerResult": { "anyOf": [{ "$ref": "#/$defs/A" }, { "$ref": "#/$defs/B" }] },
            "Holder": { "properties": { "r": { "$ref": "#/$defs/ServerResult" } } }
        } });
        let err = drop_undiscriminated_unions(&mut schema).unwrap_err();
        assert!(err.contains("ServerResult"), "{err}");
    }

    #[test]
    fn flattens_allof_with_rfc6901_escaped_ref_names() {
        let mut schema = json!({
            "$defs": {
                "a/b~c": {
                    "type": "object",
                    "properties": { "k": { "type": "string" } }
                },
                "Target": {
                    "allOf": [{ "$ref": "#/$defs/a~1b~0c" }]
                }
            }
        });
        assert_eq!(flatten_all_of(&mut schema).unwrap(), 1);
        assert!(schema["$defs"]["Target"]["properties"].get("k").is_some());
    }

    #[test]
    fn drop_batches_removes_batch_defs_and_array_union_members() {
        let mut schema = json!({
            "definitions": {
                "JSONRPCBatchRequest": { "type": "array" },
                "JSONRPCBatchResponse": { "type": "array" },
                "JSONRPCMessage": {
                    "anyOf": [
                        { "$ref": "#/definitions/JSONRPCRequest" },
                        { "type": "array", "items": {} }
                    ]
                }
            }
        });
        assert_eq!(drop_batches(&mut schema), 3);
        assert!(schema["definitions"].get("JSONRPCBatchRequest").is_none());
        assert_eq!(
            schema["definitions"]["JSONRPCMessage"]["anyOf"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}
