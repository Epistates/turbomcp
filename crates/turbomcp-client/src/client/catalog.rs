use super::*;

/// What the last `tools/list` said, and which `tools/list_changed` it is
/// current to.
#[derive(Default)]
pub(super) struct ToolCatalog {
    pub(super) facts: HashMap<String, ToolFacts>,
    /// The listing before this one, whose compiled schemas a tool that
    /// hasn't changed keeps.
    pub(super) previous: HashMap<String, ToolFacts>,
    pub(super) generation: u64,
    /// The generation `facts` were completely listed at (every page), or
    /// `None` while they hold only what a caller paging by hand fetched.
    pub(super) listed: Option<u64>,
    /// The generation a listing this client ran on its own failed at: not
    /// tried again on its own until the server says its tools changed.
    pub(super) failed: Option<u64>,
    /// Bumped each time a listing changes `facts`, or one this client ran on
    /// its own fails, so a caller can tell whether the catalog was tried
    /// again since it last looked.
    pub(super) epoch: u64,
}

impl Client {
    /// What `tools/list` said about `name`, unless the server has since said
    /// its tools changed: a tool's `outputSchema` or `taskSupport` may be
    /// different now, and holding a call to the old one refused results the
    /// server was right to send.
    pub(super) fn tool_facts(&self, name: &str) -> Option<ToolFacts> {
        let catalog = self.tools.lock();
        (catalog.generation == self.conn.tools_generation())
            .then(|| catalog.facts.get(name).cloned())
            .flatten()
    }

    /// [`tool_facts`](Self::tool_facts), with the catalog's epoch when read.
    #[cfg(feature = "schema-validation")]
    pub(super) fn tool_facts_at(&self, name: &str) -> Option<(ToolFacts, u64)> {
        let catalog = self.tools.lock();
        (catalog.generation == self.conn.tools_generation())
            .then(|| catalog.facts.get(name).cloned())
            .flatten()
            .map(|facts| (facts, catalog.epoch))
    }

    /// Whether a complete listing finished since the server last said its
    /// tools changed.
    pub(super) fn listed_completely(&self) -> bool {
        self.tools.lock().listed == Some(self.conn.tools_generation())
    }

    /// Learn the tools again before a call, when what this client knew is out
    /// of date. Only a catalog that was listed completely is relisted: a
    /// client that never listed doesn't start now, and one paging by hand
    /// isn't made to fetch every page behind its back. Until the listing
    /// succeeds, the facts are unknown (no mirrors, no validation).
    pub(super) async fn refresh_stale_tools(&self) {
        let stale = |catalog: &ToolCatalog, generation: u64| {
            catalog.listed.is_some_and(|listed| listed != generation)
                && catalog.failed != Some(generation)
        };
        if stale(&self.tools.lock(), self.conn.tools_generation()) {
            self.relist_tools(stale).await;
        }
    }

    /// List every tool on behalf of whoever needs it now. A caller arriving
    /// while a listing runs waits for it rather than starting its own, then
    /// asks `needed` (with the catalog and the current generation) whether a
    /// listing is still called for. Cached `tools/list` pages are dropped
    /// first: whatever sent the caller here says they may be out of date. A
    /// failure is logged and remembered for its generation, so the calls
    /// after it don't each pay for another. Returns whether a listing ran
    /// and succeeded.
    pub(super) async fn relist_tools(
        &self,
        needed: impl FnOnce(&ToolCatalog, u64) -> bool,
    ) -> bool {
        let _turn = self.relisting.lock().await;
        let generation = self.conn.tools_generation();
        if !needed(&self.tools.lock(), generation) {
            return false;
        }
        if let Some(cache) = &self.cache {
            cache.forget(request::TOOLS_LIST);
        }
        match self.list_all_tools().await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, "could not learn the server's tools; calls go ahead without them");
                let mut catalog = self.tools.lock();
                catalog.failed = Some(generation);
                catalog.epoch += 1;
                false
            }
        }
    }
}

/// What a `tools/list` entry commits the server to, kept per tool name so
/// every `call_tool` can honour it.
#[derive(Clone, Default)]
pub(super) struct ToolFacts {
    /// The `x-mcp-header` mirrors (empty off 2026-07-28 Streamable HTTP).
    pub(super) headers: Vec<HeaderParam>,
    /// `execution.taskSupport`; `None` is the spec's "not present".
    pub(super) task_support: Option<neutral::TaskSupport>,
    /// The compiled `outputSchema`, if the tool declares one that compiles.
    #[cfg(feature = "schema-validation")]
    pub(super) output: Option<Arc<jsonschema::Validator>>,
    /// The schema `output` was compiled from.
    #[cfg(feature = "schema-validation")]
    pub(super) output_schema: Option<Value>,
    /// A result broke `output`, and listing again found the same schema:
    /// another violation is the server's, with no listing to try first.
    #[cfg(feature = "schema-validation")]
    pub(super) rechecked: bool,
}

impl ToolFacts {
    /// What `tool` commits the server to. An `outputSchema` the `previous`
    /// listing already compiled is kept, so a server that re-lists on every
    /// change doesn't make each listing compile every schema again.
    pub(super) fn learn(
        tool: &neutral::Tool,
        headers: Vec<HeaderParam>,
        previous: Option<&Self>,
    ) -> Self {
        #[cfg(not(feature = "schema-validation"))]
        let _ = previous;
        #[cfg(feature = "schema-validation")]
        let unchanged =
            previous.filter(|p| p.output_schema.is_some() && p.output_schema == tool.output_schema);
        #[cfg(feature = "schema-validation")]
        let rechecked = unchanged.is_some_and(|p| p.rechecked);
        #[cfg(feature = "schema-validation")]
        let unchanged = unchanged.and_then(|p| p.output.clone());
        // A schema that doesn't compile, or is over the budget every compile
        // site shares, can't be checked. That's the server's bug, and dropping
        // the tool over it would punish the caller for it, so the tool stays
        // callable and its results go unvalidated.
        #[cfg(feature = "schema-validation")]
        let output = unchanged.or_else(|| {
            let schema = tool.output_schema.as_ref()?;
            if !turbomcp_core::budget::schema_within_budget(schema) {
                tracing::warn!(
                    tool = %tool.name,
                    "outputSchema exceeds the schema budget ({}); \
                     this tool's results are not validated",
                    turbomcp_core::budget::SchemaBudget
                );
                return None;
            }
            crate::handler::compile_peer_schema(schema)
                .map(Arc::new)
                .inspect_err(|e| {
                    tracing::warn!(
                        tool = %tool.name,
                        error = %e,
                        "outputSchema does not compile; this tool's results are not validated"
                    );
                })
                .ok()
        });
        Self {
            headers,
            task_support: tool.task_support,
            #[cfg(feature = "schema-validation")]
            output_schema: output.as_ref().and(tool.output_schema.clone()),
            #[cfg(feature = "schema-validation")]
            output,
            #[cfg(feature = "schema-validation")]
            rechecked,
        }
    }
}

/// One `x-mcp-header`-annotated tool parameter: the header-name portion
/// (mirrored as `Mcp-Param-{header}`) and the `properties` path to its value
/// in the call arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HeaderParam {
    pub(super) header: String,
    pub(super) path: Vec<String>,
}

/// Collect a tool's `x-mcp-header` annotations, enforcing the transports
/// spec's constraints. `Err` names the violation — a client using Streamable
/// HTTP MUST then reject the whole tool definition (exclude it from
/// `tools/list` and warn).
///
/// Constraints checked: the annotation is a string (the obsolete boolean form
/// is tolerated as "use the property name"), a valid RFC 9110 field-name
/// token, case-insensitively unique within the schema, applied only to
/// primitive `string`/`integer`/`boolean` parameters (never `number`), and
/// only on properties *statically reachable* through chains of `properties`
/// keys — an annotation under `items`, composition/conditional keywords,
/// `$ref`, or `$defs` invalidates the tool.
pub(super) fn header_params_from_schema(input_schema: &Value) -> Result<Vec<HeaderParam>, String> {
    let mut found = Vec::new();
    scan(input_schema, true, &mut Vec::new(), &mut found)?;
    let mut seen = std::collections::HashSet::new();
    for param in &found {
        if !seen.insert(param.header.to_ascii_lowercase()) {
            return Err(format!(
                "duplicate x-mcp-header name {:?} (names are case-insensitively unique)",
                param.header
            ));
        }
    }
    return Ok(found);

    /// Walk every node; `reachable` is true only along root→`properties`→…
    /// chains. An `x-mcp-header` on any other node is invalid.
    fn scan(
        node: &Value,
        reachable: bool,
        path: &mut Vec<String>,
        found: &mut Vec<HeaderParam>,
    ) -> Result<(), String> {
        let Value::Object(map) = node else {
            if let Value::Array(items) = node {
                for item in items {
                    scan(item, false, path, found)?;
                }
            }
            return Ok(());
        };
        if let Some(annotation) = map.get("x-mcp-header") {
            if !reachable || path.is_empty() {
                return Err(format!(
                    "x-mcp-header at {:?} is not statically reachable via `properties` chains",
                    path.join(".")
                ));
            }
            // The value names the header. A pre-release revision of SEP-2243
            // spelled it `true` ("mirror under the property's own name"), but
            // a boolean isn't a name, and a tool breaking the constraints
            // MUST be rejected.
            let header = match annotation {
                Value::String(s) => s.clone(),
                _ => {
                    return Err(format!(
                        "invalid x-mcp-header value at {:?}",
                        path.join(".")
                    ));
                }
            };
            if !mcp_headers::is_valid_header_name(&header) {
                return Err(format!(
                    "x-mcp-header {header:?} at {:?} is not a valid header-name token",
                    path.join(".")
                ));
            }
            // One primitive, optionally nullable: the transports spec says a
            // `null` value omits the header, so nullable annotated parameters
            // exist, and `Option<T>` renders as `[T, "null"]`.
            let primitive =
                |t: &Value| matches!(t.as_str(), Some("string" | "integer" | "boolean"));
            let typed = match map.get("type") {
                Some(Value::Array(types)) => {
                    let mut non_null = types.iter().filter(|t| t.as_str() != Some("null"));
                    non_null.next().is_some_and(primitive) && non_null.next().is_none()
                }
                Some(t) => primitive(t),
                None => false,
            };
            if !typed {
                return Err(format!(
                    "x-mcp-header at {:?} requires a primitive string/integer/boolean parameter",
                    path.join(".")
                ));
            }
            found.push(HeaderParam {
                header,
                path: path.clone(),
            });
        }
        for (key, child) in map {
            if key == "properties" && reachable {
                if let Value::Object(props) = child {
                    for (name, prop) in props {
                        path.push(name.clone());
                        scan(prop, true, path, found)?;
                        path.pop();
                    }
                }
            } else if key != "x-mcp-header" {
                // Everything else (items, oneOf/anyOf/allOf/not, if/then/else,
                // $defs, …) breaks static reachability for what's below it.
                scan(child, false, path, found)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod header_param_tests {
    use super::*;

    #[test]
    fn collects_string_annotations_and_nested_paths() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": { "type": "string", "x-mcp-header": "Region" },
                "options": {
                    "type": "object",
                    "properties": {
                        "tier": { "type": "integer", "x-mcp-header": "Tier" }
                    }
                },
                "query": { "type": "string" }
            }
        });
        let mut params = header_params_from_schema(&schema).unwrap();
        params.sort_by(|a, b| a.header.cmp(&b.header));
        assert_eq!(
            params,
            vec![
                HeaderParam {
                    header: "Region".into(),
                    path: vec!["region".into()],
                },
                HeaderParam {
                    header: "Tier".into(),
                    path: vec!["options".into(), "tier".into()],
                },
            ]
        );
    }

    /// "Clients using the Streamable HTTP transport MUST reject tool
    /// definitions where any `x-mcp-header` value violates these
    /// constraints": the value is the header's name, and `true` (a
    /// pre-release spelling) is not one.
    #[test]
    fn rejects_the_pre_release_boolean_form() {
        let schema = json!({
            "type": "object",
            "properties": { "region": { "type": "string", "x-mcp-header": true } }
        });
        assert!(header_params_from_schema(&schema).is_err());
    }

    /// A `null` value omits the header, so a nullable primitive (how
    /// `Option<T>` renders) is a valid target. Anything else in the array
    /// is not.
    #[test]
    fn accepts_nullable_primitives_only() {
        let nullable = json!({
            "type": "object",
            "properties": { "zone": { "type": ["string", "null"], "x-mcp-header": "Zone" } }
        });
        assert_eq!(
            header_params_from_schema(&nullable).unwrap()[0].header,
            "Zone"
        );

        for bad in [
            json!(["string", "integer"]),
            json!(["null"]),
            json!(["number", "null"]),
        ] {
            let schema = json!({
                "type": "object",
                "properties": { "a": { "type": bad, "x-mcp-header": "A" } }
            });
            assert!(header_params_from_schema(&schema).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_constraint_violations() {
        // Not a tchar token.
        let bad_name = json!({
            "type": "object",
            "properties": { "a": { "type": "string", "x-mcp-header": "has space" } }
        });
        assert!(header_params_from_schema(&bad_name).is_err());

        // `number` is not permitted (integers only).
        let number_type = json!({
            "type": "object",
            "properties": { "a": { "type": "number", "x-mcp-header": "A" } }
        });
        assert!(header_params_from_schema(&number_type).is_err());

        // Case-insensitively duplicate names.
        let dupes = json!({
            "type": "object",
            "properties": {
                "a": { "type": "string", "x-mcp-header": "Region" },
                "b": { "type": "string", "x-mcp-header": "region" }
            }
        });
        assert!(header_params_from_schema(&dupes).is_err());

        // Not statically reachable: inside a composition keyword.
        let unreachable = json!({
            "type": "object",
            "properties": {
                "a": {
                    "oneOf": [
                        { "type": "string", "x-mcp-header": "A" },
                        { "type": "integer" }
                    ]
                }
            }
        });
        assert!(header_params_from_schema(&unreachable).is_err());

        // Not statically reachable: inside `items`.
        let in_items = json!({
            "type": "object",
            "properties": {
                "a": {
                    "type": "array",
                    "items": { "type": "string", "x-mcp-header": "A" }
                }
            }
        });
        assert!(header_params_from_schema(&in_items).is_err());
    }
}

/// One call's options, resolved: the `_meta` its requests carry and how each
/// waits. Holding it keeps the call's progress route alive.
#[derive(Default)]
pub(super) struct Prepared {
    pub(super) meta: Map<String, Value>,
    pub(super) timeout: Option<Duration>,
    pub(super) reset_on_progress: bool,
    pub(super) progress: Option<Registration>,
    /// The call's own input handlers, if it has any.
    pub(super) input: Option<ClientHandlers>,
}

impl Prepared {
    /// Merge this call's `_meta` into a request's params, beside whatever is
    /// there already (the `#[mcp_header]` mirror signal, typically).
    pub(super) fn stamp(&self, params: &mut Map<String, Value>) {
        if self.meta.is_empty() {
            return;
        }
        if let Some(meta) = params
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
        {
            meta.extend(self.meta.clone());
        }
    }

    pub(super) fn wait(&self) -> Wait {
        Wait {
            timeout: self.timeout,
            progress: self
                .progress
                .as_ref()
                .filter(|_| self.reset_on_progress)
                .map(|registration| registration.ticks.clone()),
            input: self.input.clone(),
        }
    }
}

#[cfg(test)]
mod tool_facts_tests {
    use super::*;

    #[cfg(feature = "schema-validation")]
    fn with_output(schema: Value) -> neutral::Tool {
        neutral::Tool::new("t", json!({ "type": "object" })).with_output_schema(schema)
    }

    /// A server that re-lists on every change doesn't make each listing
    /// compile every schema again.
    #[test]
    #[cfg(feature = "schema-validation")]
    fn an_unchanged_output_schema_is_compiled_once() {
        let tool =
            with_output(json!({ "type": "object", "properties": { "n": { "type": "integer" } } }));
        let first = ToolFacts::learn(&tool, Vec::new(), None);
        let again = ToolFacts::learn(&tool, Vec::new(), Some(&first));
        assert!(Arc::ptr_eq(
            first.output.as_ref().unwrap(),
            again.output.as_ref().unwrap()
        ));
        let changed = ToolFacts::learn(
            &with_output(json!({ "type": "object" })),
            Vec::new(),
            Some(&first),
        );
        assert!(!Arc::ptr_eq(
            first.output.as_ref().unwrap(),
            changed.output.as_ref().unwrap()
        ));
    }

    /// A server's `outputSchema` gets the budget every compile site shares;
    /// over it, the tool stays callable and its results go unvalidated.
    #[test]
    #[cfg(feature = "schema-validation")]
    fn an_output_schema_over_the_budget_is_not_compiled() {
        let mut deep = json!({ "type": "object" });
        for _ in 0..turbomcp_core::budget::MAX_SCHEMA_DEPTH {
            deep = json!({ "type": "object", "properties": { "x": deep } });
        }
        assert!(
            ToolFacts::learn(&with_output(deep), Vec::new(), None)
                .output
                .is_none()
        );
    }

    /// "Extension identifiers MUST" follow the `_meta` key naming rules with
    /// a prefix; the server refuses such an id, and so does the client.
    #[test]
    #[should_panic(expected = "must follow the `_meta` key naming rules")]
    fn an_extension_id_without_a_prefix_is_refused() {
        let _ = ClientBuilder::new("c", "1").with_extension("tasks", json!({}));
    }
}
