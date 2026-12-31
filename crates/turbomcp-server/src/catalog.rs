//! Authoritative component lookup and bounded schema compilation.
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};
#[cfg(feature = "schema-validation")]
use turbomcp_core::McpErrorKind;
#[cfg(feature = "schema-validation")]
use turbomcp_core::budget::{
    MAX_PATTERN_BACKTRACK, MAX_PATTERN_BYTES, MAX_PATTERN_DFA_BYTES, SchemaBudget,
    schema_within_budget,
};
use turbomcp_core::{McpError, McpResult};
use turbomcp_protocol::neutral;

/// Feed `value`'s structure into `hasher`, objects in key order. Two equal
/// values with keys in different orders hash differently, which costs a
/// cache miss and nothing else.
#[cfg(feature = "schema-validation")]
fn hash_value(value: &Value, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash as _;
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => (1u8, b).hash(hasher),
        Value::Number(n) => (2u8, n.to_string()).hash(hasher),
        Value::String(s) => (3u8, s).hash(hasher),
        Value::Array(items) => {
            (4u8, items.len()).hash(hasher);
            for item in items {
                hash_value(item, hasher);
            }
        }
        Value::Object(map) => {
            (5u8, map.len()).hash(hasher);
            for (k, v) in map {
                k.hash(hasher);
                hash_value(v, hasher);
            }
        }
    }
}

/// Compatibility lookup for dynamic providers. Providers with a direct index
/// should override the capability's lookup method to avoid enumeration.
pub(crate) async fn find<T, F, Fut>(
    mut fetch: F,
    matches: impl Fn(&T) -> bool,
) -> McpResult<Option<T>>
where
    F: FnMut(neutral::ListParams) -> Fut,
    Fut: Future<Output = McpResult<(Vec<T>, Option<String>)>>,
{
    let mut params = neutral::ListParams::default();
    let mut seen = HashSet::new();
    for _ in 0..10_000 {
        let (items, next) = fetch(params).await?;
        if let Some(item) = items.into_iter().find(&matches) {
            return Ok(Some(item));
        }
        let Some(cursor) = next else { return Ok(None) };
        if !seen.insert(cursor.clone()) {
            return Err(McpError::internal("catalog cursor did not advance"));
        }
        params = neutral::ListParams::with_cursor(cursor);
    }
    Err(McpError::internal("catalog page limit exceeded"))
}

/// Compiled validators kept by default; see
/// [`ServerBuilder::with_schema_cache_capacity`](crate::ServerBuilder::with_schema_cache_capacity).
pub(crate) const DEFAULT_SCHEMA_CACHE: u64 = 256;

/// Tool definitions derived from another one (renamed by a composite), each
/// kept for as
/// long as the definition it came from is the one its server hands out.
///
/// Deriving makes a new `Arc`, and the dispatcher's validator cache is keyed
/// by the tool's `Arc` first: a fresh copy per call misses it and has the
/// compiled schema found by hashing the whole schema instead. The source is
/// held weakly: while it is alive its address can't be reused, so a pointer
/// match means the same definition, and a server that rebuilds its catalogue
/// gets a fresh derivation.
#[derive(Clone)]
pub(crate) struct DerivedTools(moka::sync::Cache<String, Arc<DerivedTool>>);

/// A derived tool and the source it was derived from.
type DerivedTool = (std::sync::Weak<neutral::Tool>, Arc<neutral::Tool>);

impl DerivedTools {
    /// As many as the dispatcher's validator cache keeps compiled schemas,
    /// which they exist to hit.
    pub(crate) fn new() -> Self {
        Self(moka::sync::Cache::new(DEFAULT_SCHEMA_CACHE))
    }

    /// What `derive` makes of `source`, under `key`: the copy made the last
    /// time, while `source` is still the same definition.
    pub(crate) fn get_or_derive(
        &self,
        key: String,
        source: &Arc<neutral::Tool>,
        derive: impl FnOnce(&neutral::Tool) -> neutral::Tool,
    ) -> Arc<neutral::Tool> {
        if let Some(kept) = self.0.get(&key)
            && kept
                .0
                .upgrade()
                .is_some_and(|own| Arc::ptr_eq(&own, source))
        {
            return Arc::clone(&kept.1);
        }
        let derived = Arc::new(derive(source));
        self.0.insert(
            key,
            Arc::new((Arc::downgrade(source), Arc::clone(&derived))),
        );
        derived
    }
}

/// One `x-mcp-header` annotation: the `{name}` portion of the
/// `Mcp-Param-{name}` header (lowercased for the case-insensitive comparison
/// the spec requires) and the `properties` chain locating the argument it
/// mirrors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeaderParam {
    pub(crate) header: String,
    pub(crate) path: Vec<String>,
}

/// Extracted `x-mcp-header` metadata for a tool's `inputSchema`, cached
/// alongside its compiled validator so `tools/call` never walks the schema
/// tree on the hot path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeaderSchemaMeta {
    /// Statically reachable `x-mcp-header` annotations (non-empty string
    /// values under chains of `properties` keys).
    pub(crate) params: Arc<[HeaderParam]>,
    /// Top-level optional property names carrying any `x-mcp-header` key,
    /// stripped when explicitly `null` prior to schema validation.
    pub(crate) optional_top_level: Arc<[String]>,
}

static EMPTY_HEADER_META: LazyLock<Arc<HeaderSchemaMeta>> =
    LazyLock::new(|| Arc::new(HeaderSchemaMeta::default()));

impl HeaderSchemaMeta {
    /// Extract header mirror metadata from `schema`. Returns a shared empty
    /// instance without allocating when `schema` declares no `x-mcp-header`
    /// annotations.
    pub(crate) fn from_schema(schema: &Value) -> Arc<Self> {
        let mut params = Vec::new();
        collect_header_params(schema, &mut Vec::new(), &mut params);
        let optional_top_level = collect_optional_top_level_headers(schema);
        if params.is_empty() && optional_top_level.is_empty() {
            return Arc::clone(&EMPTY_HEADER_META);
        }
        Arc::new(Self {
            params: params.into(),
            optional_top_level: optional_top_level.into(),
        })
    }
}

/// Collect a tool `inputSchema`'s `x-mcp-header` annotations.
///
/// Only *statically reachable* properties count, which the spec defines as a
/// chain consisting solely of `properties` keys: an annotation under `items`,
/// a composition keyword (`oneOf`/`anyOf`/`allOf`/`not`), a conditional
/// (`if`/`then`/`else`), or behind a `$ref` is invalid and is ignored here
/// rather than half-honored. Recursing only through `properties` is what
/// enforces that.
fn collect_header_params(schema: &Value, path: &mut Vec<String>, out: &mut Vec<HeaderParam>) {
    if path.len() >= turbomcp_core::budget::MAX_SCHEMA_DEPTH {
        return;
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (name, subschema) in properties {
        path.push(name.clone());
        if let Some(header) = subschema.get("x-mcp-header").and_then(Value::as_str)
            && !header.is_empty()
        {
            out.push(HeaderParam {
                header: header.to_ascii_lowercase(),
                path: path.clone(),
            });
        }
        collect_header_params(subschema, path, out);
        path.pop();
    }
}

/// Top-level optional property names carrying any `x-mcp-header` key.
fn collect_optional_top_level_headers(schema: &Value) -> Vec<String> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .filter(|(name, prop)| {
            prop.get("x-mcp-header").is_some() && !required.contains(&name.as_str())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Cached per-tool entry returned by [`Validators::prepare_tool`].
pub(crate) struct PreparedValidator {
    pub(crate) headers: Arc<HeaderSchemaMeta>,
    #[cfg(feature = "schema-validation")]
    validator: Arc<jsonschema::Validator>,
}

impl PreparedValidator {
    pub(crate) fn validate(&self, arguments: &Value) -> McpResult<()> {
        #[cfg(feature = "schema-validation")]
        {
            check(&self.validator, arguments)
        }
        #[cfg(not(feature = "schema-validation"))]
        {
            let _ = arguments;
            Ok(())
        }
    }
}

/// Cache keyed by the complete schema, not a tool name or a first caller's
/// catalog. Changed definitions acquire a new validator; errors aren't cached.
///
/// Looked up on every call, so the key is a structural hash of the schema
/// (no serialization, no allocation) and a hit is confirmed by comparing the
/// schema itself: a hash collision costs a recompile, never the wrong
/// validator.
///
/// A tool shared as an `Arc` (every `#[server]` tool, a gateway's while its
/// catalogue is fresh) skips even that: its input validator and extracted
/// `x-mcp-header` metadata are also kept by the tool's address, beside a
/// `Weak` to it. A held `Weak` keeps the allocation from being freed or
/// reused, so while the `Weak` upgrades to this very `Arc` the schema is the
/// one compiled, and a call neither hashes nor compares it.
#[cfg(feature = "schema-validation")]
pub(crate) struct Validators {
    by_schema: moka::sync::Cache<u64, Arc<BySchema>>,
    by_tool: moka::sync::Cache<usize, Arc<ByTool>>,
}

/// Header-metadata cache stub when the `schema-validation` feature is disabled.
#[cfg(not(feature = "schema-validation"))]
pub(crate) struct Validators {
    by_tool: moka::sync::Cache<usize, Arc<ByToolMeta>>,
}

/// Extracted header metadata and the shared tool it belongs to.
#[cfg(not(feature = "schema-validation"))]
type ByToolMeta = (Weak<neutral::Tool>, Arc<HeaderSchemaMeta>);

/// A compiled validator, extracted header metadata, and the schema they were
/// derived from.
#[cfg(feature = "schema-validation")]
type BySchema = (Value, Arc<jsonschema::Validator>, Arc<HeaderSchemaMeta>);

/// A compiled input validator, extracted header metadata, and the shared tool
/// they belong to.
#[cfg(feature = "schema-validation")]
type ByTool = (
    Weak<neutral::Tool>,
    Arc<jsonschema::Validator>,
    Arc<HeaderSchemaMeta>,
);

impl Default for Validators {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_SCHEMA_CACHE)
    }
}

#[cfg(not(feature = "schema-validation"))]
impl Validators {
    pub(crate) fn with_capacity(capacity: u64) -> Self {
        Self {
            by_tool: moka::sync::Cache::new(capacity),
        }
    }

    pub(crate) fn prepare_tool(&self, tool: &Arc<neutral::Tool>) -> McpResult<PreparedValidator> {
        let key = Arc::as_ptr(tool) as usize;
        if let Some(entry) = self.by_tool.get(&key)
            && entry
                .0
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, tool))
        {
            return Ok(PreparedValidator {
                headers: Arc::clone(&entry.1),
            });
        }
        let headers = HeaderSchemaMeta::from_schema(&tool.input_schema);
        self.by_tool
            .insert(key, Arc::new((Arc::downgrade(tool), Arc::clone(&headers))));
        Ok(PreparedValidator { headers })
    }

    pub(crate) fn output(
        &self,
        _schema: Option<&Value>,
        result: neutral::CallToolResult,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(result)
    }
}

#[cfg(feature = "schema-validation")]
impl Validators {
    pub(crate) fn with_capacity(capacity: u64) -> Self {
        Self {
            by_schema: moka::sync::Cache::new(capacity),
            by_tool: moka::sync::Cache::new(capacity),
        }
    }

    /// Look up (or compile) the cached validator and extracted header metadata
    /// for `tool`.
    ///
    /// A root that can't describe an object is the server's bug (the spec
    /// types `inputSchema` as `type: "object"`): every call would fail, so it
    /// is refused as one, naming the tool, rather than read by the model as
    /// bad arguments.
    pub(crate) fn prepare_tool(&self, tool: &Arc<neutral::Tool>) -> McpResult<PreparedValidator> {
        let key = Arc::as_ptr(tool) as usize;
        if let Some(entry) = self.by_tool.get(&key)
            && entry
                .0
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, tool))
        {
            return Ok(PreparedValidator {
                validator: Arc::clone(&entry.1),
                headers: Arc::clone(&entry.2),
            });
        }
        if !neutral::is_object_root(&tool.input_schema) {
            return Err(McpError::internal(format!(
                "tool `{}` has an inputSchema whose root is not `type: \"object\"`",
                tool.name
            )));
        }
        let (validator, headers) = self.validator_with_headers(&tool.input_schema)?;
        self.by_tool.insert(
            key,
            Arc::new((
                Arc::downgrade(tool),
                Arc::clone(&validator),
                Arc::clone(&headers),
            )),
        );
        Ok(PreparedValidator { headers, validator })
    }

    /// Validate a `tools/call`'s arguments against the tool's `inputSchema`:
    /// the validator found by the tool's identity while that `Arc` lives, by
    /// its schema otherwise.
    #[cfg(test)]
    pub(crate) fn input_for(&self, tool: &Arc<neutral::Tool>, arguments: &Value) -> McpResult<()> {
        self.prepare_tool(tool)?.validate(arguments)
    }

    pub(crate) fn output(
        &self,
        schema: Option<&Value>,
        result: neutral::CallToolResult,
    ) -> McpResult<neutral::CallToolResult> {
        if !result.is_error
            && let Some(schema) = schema
        {
            let value = result.structured_content.as_ref().ok_or_else(|| {
                McpError::internal("tool outputSchema requires structuredContent")
            })?;
            self.validate(schema, value).map_err(|e| match e.kind() {
                McpErrorKind::InvalidParams => {
                    McpError::internal("tool structuredContent violates outputSchema")
                }
                _ => e,
            })?;
        }
        Ok(result)
    }

    pub(crate) fn validate(&self, schema: &Value, value: &Value) -> McpResult<()> {
        check(&self.validator_with_headers(schema)?.0, value)
    }

    /// The compiled validator and extracted header metadata for `schema`, from
    /// the cache or compiled now.
    fn validator_with_headers(
        &self,
        schema: &Value,
    ) -> McpResult<(Arc<jsonschema::Validator>, Arc<HeaderSchemaMeta>)> {
        let key = {
            use std::hash::Hasher as _;
            let mut hasher = std::hash::DefaultHasher::new();
            hash_value(schema, &mut hasher);
            hasher.finish()
        };
        Ok(
            match self.by_schema.get(&key).filter(|entry| entry.0 == *schema) {
                Some(entry) => (Arc::clone(&entry.1), Arc::clone(&entry.2)),
                None => {
                    let v = Arc::new(compile(schema)?);
                    let headers = HeaderSchemaMeta::from_schema(schema);
                    self.by_schema.insert(
                        key,
                        Arc::new((schema.clone(), Arc::clone(&v), Arc::clone(&headers))),
                    );
                    (v, headers)
                }
            },
        )
    }
}

#[cfg(feature = "schema-validation")]
/// `value` against a compiled `validator`.
fn check(validator: &jsonschema::Validator, value: &Value) -> McpResult<()> {
    validator
        .validate(value)
        .map_err(|e| McpError::invalid_params(format!("invalid arguments (inputSchema): {e}")))
}

#[cfg(feature = "schema-validation")]
/// Compile `schema` within the budget. An unknown `$schema` is reported as an
/// unsupported dialect (basic/index.mdx: "return an error indicating the
/// dialect is not supported"), not as a malformed schema.
fn compile(schema: &Value) -> McpResult<jsonschema::Validator> {
    compile_peer_schema(schema, "tool schema")
}

#[cfg(feature = "schema-validation")]
/// Compile a peer-supplied or handler-provided JSON Schema strictly offline
/// within the shared DoS budget and bounded `fancy_regex` limits.
pub(crate) fn compile_peer_schema(schema: &Value, label: &str) -> McpResult<jsonschema::Validator> {
    // A gateway compiles schemas an upstream wrote, so the budget comes first.
    if !schema_within_budget(schema) {
        return Err(McpError::internal(format!(
            "{label} exceeds the validation budget ({SchemaBudget})"
        )));
    }
    peer_schema_options()
        .build(schema)
        .map_err(|e| match e.kind() {
            jsonschema::error::ValidationErrorKind::Referencing(
                jsonschema::ReferencingError::UnknownSpecification { specification },
            ) => McpError::internal(format!(
                "unsupported JSON Schema dialect `{specification}` in {label}"
            )),
            _ => McpError::internal(format!("invalid {label}: {e}")),
        })
}

#[cfg(feature = "schema-validation")]
/// How a schema someone else wrote is compiled: strictly offline (never
/// dereferencing external `http(s):` or `file:` `$ref`s even under Cargo
/// feature unification) and with regular expressions held to the budget's size
/// and backtracking limits, far below the engine's own defaults.
fn peer_schema_options() -> jsonschema::ValidationOptions<'static> {
    jsonschema::options().offline().with_pattern_options(
        jsonschema::PatternOptions::fancy_regex()
            .size_limit(MAX_PATTERN_BYTES)
            .dfa_size_limit(MAX_PATTERN_DFA_BYTES)
            .backtrack_limit(MAX_PATTERN_BACKTRACK),
    )
}

#[cfg(all(test, feature = "schema-validation"))]
mod tests {
    use super::*;
    use serde_json::{Map, json};
    use turbomcp_core::McpErrorKind;
    use turbomcp_core::budget::{MAX_SCHEMA_DEPTH, MAX_SCHEMA_NODES};

    /// Validate `arguments` for a tool `name` with `schema`, as a call would.
    fn input(v: &Validators, name: &str, schema: &Value, arguments: &Value) -> McpResult<()> {
        v.input_for(
            &Arc::new(neutral::Tool::new(name, schema.clone())),
            arguments,
        )
    }

    /// The fast path answers for the very tool it compiled, never for
    /// another `Arc`: a tool rebuilt with a stricter schema is validated
    /// against that one.
    #[test]
    fn a_shared_tools_validator_follows_the_tool() {
        let v = Validators::default();
        let loose = Arc::new(neutral::Tool::new("t", json!({ "type": "object" })));
        v.input_for(&loose, &json!({})).unwrap();
        v.input_for(&loose, &json!({})).unwrap();
        let strict = Arc::new(neutral::Tool::new(
            "t",
            json!({ "type": "object", "required": ["q"] }),
        ));
        assert!(matches!(
            v.input_for(&strict, &json!({})),
            Err(e) if matches!(e.kind(), McpErrorKind::InvalidParams)
        ));
        drop(loose);
        let again = Arc::new(neutral::Tool::new(
            "t",
            json!({ "type": "object", "required": ["z"] }),
        ));
        assert!(v.input_for(&again, &json!({})).is_err());
    }

    #[test]
    fn an_untyped_object_root_validates_its_properties() {
        let v = Validators::default();
        let schema = json!({ "properties": { "q": { "type": "string" } }, "required": ["q"] });
        input(&v, "search", &schema, &json!({ "q": "x" })).unwrap();
        assert!(matches!(
            input(&v, "search", &schema, &json!({})),
            Err(e) if matches!(e.kind(), McpErrorKind::InvalidParams)
        ));
    }

    #[test]
    fn a_non_object_root_is_the_servers_error() {
        let err = input(
            &Validators::default(),
            "bad",
            &json!({ "type": "string" }),
            &json!({}),
        )
        .unwrap_err();
        assert!(matches!(err.kind(), McpErrorKind::Internal), "{err:?}");
        assert!(err.to_string().contains("`bad`"), "{err}");
    }

    #[test]
    fn an_unknown_dialect_says_so() {
        let schema = json!({ "$schema": "https://example.com/my-dialect", "type": "object" });
        let err = input(&Validators::default(), "t", &schema, &json!({})).unwrap_err();
        assert!(matches!(err.kind(), McpErrorKind::Internal), "{err:?}");
        assert!(
            err.to_string().contains("unsupported JSON Schema dialect"),
            "{err}"
        );
    }

    #[test]
    fn a_schema_over_budget_is_refused_before_compiling() {
        let mut deep = json!({ "type": "object" });
        for _ in 0..MAX_SCHEMA_DEPTH {
            deep = json!({ "type": "object", "properties": { "x": deep } });
        }
        let err = input(&Validators::default(), "deep", &deep, &json!({})).unwrap_err();
        assert!(err.to_string().contains("validation budget"), "{err}");

        let wide: Map<String, Value> = (0..MAX_SCHEMA_NODES)
            .map(|i| (format!("p{i}"), json!({ "type": "string" })))
            .collect();
        let wide = json!({ "type": "object", "properties": wide });
        let err = input(&Validators::default(), "wide", &wide, &json!({})).unwrap_err();
        assert!(err.to_string().contains("validation budget"), "{err}");
    }

    /// A pattern that compiles past the budget's size limit is refused; one
    /// within it still validates.
    #[test]
    fn a_pattern_past_the_size_limit_does_not_compile() {
        let schema = |pattern: &str| json!({ "type": "object", "properties": { "s": { "type": "string", "pattern": pattern } } });
        let err = input(
            &Validators::default(),
            "huge",
            &schema("a{100000}b{100000}"),
            &json!({ "s": "a" }),
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid tool schema"), "{err}");
        input(
            &Validators::default(),
            "small",
            &schema("^a+$"),
            &json!({ "s": "aaa" }),
        )
        .expect("a normal pattern compiles and matches");
    }

    #[test]
    fn an_output_schema_that_does_not_compile_is_not_reported_as_a_violation() {
        let mut result = neutral::CallToolResult::text("{\"n\":1}");
        result.structured_content = Some(json!({ "n": 1 }));
        let schema = json!({ "$schema": "https://example.com/x", "type": "object" });
        let err = Validators::default()
            .output(Some(&schema), result)
            .unwrap_err();
        assert!(err.to_string().contains("dialect"), "{err}");
    }

    #[test]
    fn external_https_relative_and_file_refs_fail_offline() {
        let v = Validators::default();
        // Relative `$ref` under an `https:` `$id` resolves to a network URI
        // and must fail offline without performing any I/O.
        let https_rel = json!({
            "$id": "https://example.com/schemas/root.json",
            "type": "object",
            "properties": {
                "addr": { "$ref": "address.json" }
            }
        });
        let err = input(&v, "rel_ref", &https_rel, &json!({})).unwrap_err();
        assert!(matches!(err.kind(), McpErrorKind::Internal), "{err:?}");

        // `file://` `$ref` must never read the local filesystem.
        let file_ref = json!({
            "type": "object",
            "properties": {
                "secret": { "$ref": "file:///etc/passwd" }
            }
        });
        let err = input(&v, "file_ref", &file_ref, &json!({})).unwrap_err();
        assert!(matches!(err.kind(), McpErrorKind::Internal), "{err:?}");

        // Shared `compile_peer_schema` helper enforces the same offline +
        // budget rules (e.g. for MRTR elicitation `requestedSchema`).
        assert!(compile_peer_schema(&https_rel, "requestedSchema").is_err());
        assert!(compile_peer_schema(&file_ref, "requestedSchema").is_err());
    }

    #[test]
    fn header_metadata_is_cached_per_tool_and_tracks_rebuilt_definitions() {
        let v = Validators::default();
        let plain = Arc::new(neutral::Tool::new(
            "plain",
            json!({ "type": "object", "properties": { "a": { "type": "string" } } }),
        ));
        let p1 = v.prepare_tool(&plain).unwrap();
        let p2 = v.prepare_tool(&plain).unwrap();
        assert!(p1.headers.params.is_empty());
        assert!(p1.headers.optional_top_level.is_empty());
        assert!(Arc::ptr_eq(&p1.headers, &p2.headers));

        let with_headers = Arc::new(neutral::Tool::new(
            "hdr",
            json!({
                "type": "object",
                "required": ["req_hdr"],
                "properties": {
                    "req_hdr": { "type": "string", "x-mcp-header": "Req" },
                    "opt_hdr": { "type": "string", "x-mcp-header": "Opt" },
                    "empty_hdr": { "type": "string", "x-mcp-header": "" },
                    "nested": {
                        "type": "object",
                        "properties": { "zone": { "type": "string", "x-mcp-header": "Zone" } }
                    },
                    "plain": { "type": "string" }
                }
            }),
        ));
        let p3 = v.prepare_tool(&with_headers).unwrap();
        assert_eq!(p3.headers.params.len(), 3);
        let opt = &*p3.headers.optional_top_level;
        assert!(opt.contains(&"opt_hdr".to_owned()));
        assert!(opt.contains(&"empty_hdr".to_owned()));
        assert!(!opt.contains(&"req_hdr".to_owned()));
        assert!(!opt.contains(&"plain".to_owned()));

        // Replacing the Arc under the same address after drop must not reuse stale metadata.
        drop(with_headers);
        let replaced = Arc::new(neutral::Tool::new("hdr", json!({ "type": "object" })));
        let p4 = v.prepare_tool(&replaced).unwrap();
        assert!(p4.headers.params.is_empty());
        assert!(p4.headers.optional_top_level.is_empty());
    }
}
