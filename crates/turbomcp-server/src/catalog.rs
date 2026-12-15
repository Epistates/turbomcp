//! Authoritative component lookup and bounded schema compilation.
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
#[cfg(feature = "schema-validation")]
use std::sync::Weak;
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

/// Cache keyed by the complete schema, not a tool name or a first caller's
/// catalog. Changed definitions acquire a new validator; errors aren't cached.
///
/// Looked up on every call, so the key is a structural hash of the schema
/// (no serialization, no allocation) and a hit is confirmed by comparing the
/// schema itself: a hash collision costs a recompile, never the wrong
/// validator.
///
/// A tool shared as an `Arc` (every `#[server]` tool, a gateway's while its
/// catalogue is fresh) skips even that: its input validator is also kept by
/// the tool's address, beside a `Weak` to it. A held `Weak` keeps the
/// allocation from being freed or reused, so while the `Weak` upgrades to
/// this very `Arc` the schema is the one compiled, and a call neither hashes
/// nor compares it.
#[cfg(feature = "schema-validation")]
pub(crate) struct Validators {
    by_schema: moka::sync::Cache<u64, Arc<BySchema>>,
    by_tool: moka::sync::Cache<usize, Arc<ByTool>>,
}

/// No-op validator stub when the `schema-validation` feature is disabled.
#[cfg(not(feature = "schema-validation"))]
pub(crate) struct Validators;

/// A compiled validator and the schema it was compiled from.
#[cfg(feature = "schema-validation")]
type BySchema = (Value, Arc<jsonschema::Validator>);

/// A compiled input validator and the shared tool it belongs to.
#[cfg(feature = "schema-validation")]
type ByTool = (Weak<neutral::Tool>, Arc<jsonschema::Validator>);

impl Default for Validators {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_SCHEMA_CACHE)
    }
}

#[cfg(not(feature = "schema-validation"))]
impl Validators {
    pub(crate) fn with_capacity(_capacity: u64) -> Self {
        Self
    }

    pub(crate) fn input_for(
        &self,
        _tool: &Arc<neutral::Tool>,
        _arguments: &Value,
    ) -> McpResult<()> {
        Ok(())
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

    /// Validate a `tools/call`'s arguments against the tool's `inputSchema`:
    /// the validator found by the tool's identity while that `Arc` lives, by
    /// its schema otherwise.
    ///
    /// A root that can't describe an object is the server's bug (the spec
    /// types `inputSchema` as `type: "object"`): every call would fail, so it
    /// is refused as one, naming the tool, rather than read by the model as
    /// bad arguments.
    pub(crate) fn input_for(&self, tool: &Arc<neutral::Tool>, arguments: &Value) -> McpResult<()> {
        let key = Arc::as_ptr(tool) as usize;
        if let Some(entry) = self.by_tool.get(&key)
            && entry
                .0
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, tool))
        {
            return check(&entry.1, arguments);
        }
        if !neutral::is_object_root(&tool.input_schema) {
            return Err(McpError::internal(format!(
                "tool `{}` has an inputSchema whose root is not `type: \"object\"`",
                tool.name
            )));
        }
        let validator = self.validator(&tool.input_schema)?;
        self.by_tool.insert(
            key,
            Arc::new((Arc::downgrade(tool), Arc::clone(&validator))),
        );
        check(&validator, arguments)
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
        check(&*self.validator(schema)?, value)
    }

    /// The compiled validator for `schema`, from the cache or compiled now.
    fn validator(&self, schema: &Value) -> McpResult<Arc<jsonschema::Validator>> {
        let key = {
            use std::hash::Hasher as _;
            let mut hasher = std::hash::DefaultHasher::new();
            hash_value(schema, &mut hasher);
            hasher.finish()
        };
        Ok(
            match self.by_schema.get(&key).filter(|entry| entry.0 == *schema) {
                Some(entry) => Arc::clone(&entry.1),
                None => {
                    let v = Arc::new(compile(schema)?);
                    self.by_schema
                        .insert(key, Arc::new((schema.clone(), Arc::clone(&v))));
                    v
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
    // A gateway compiles schemas an upstream wrote, so the budget comes first.
    if !schema_within_budget(schema) {
        return Err(McpError::internal(format!(
            "tool schema exceeds the validation budget ({SchemaBudget})"
        )));
    }
    peer_schema_options()
        .build(schema)
        .map_err(|e| match e.kind() {
            jsonschema::error::ValidationErrorKind::Referencing(
                jsonschema::ReferencingError::UnknownSpecification { specification },
            ) => McpError::internal(format!(
                "unsupported JSON Schema dialect `{specification}` in tool schema"
            )),
            _ => McpError::internal(format!("invalid tool schema: {e}")),
        })
}

#[cfg(feature = "schema-validation")]
/// How a schema someone else wrote is compiled: its regular expressions are
/// held to the budget's size and backtracking limits, far below the engine's
/// own defaults.
fn peer_schema_options() -> jsonschema::ValidationOptions<'static> {
    jsonschema::options().with_pattern_options(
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
}
