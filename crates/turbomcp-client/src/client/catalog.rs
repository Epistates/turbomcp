use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::RwLock;

use super::*;
use turbomcp_service::spi::mcp_headers::HeaderParam;
#[cfg(test)]
use turbomcp_service::spi::mcp_headers::header_params_from_schema;

/// Sentinel stored in atomic generation slots when `Option<u64>` is `None`.
const NO_GEN: u64 = u64::MAX;

/// Concurrency-friendly wrapper over [`ToolCatalog`]: readers take a shared
/// [`RwLock`] (and skip locking altogether when the catalog is empty or
/// already current via atomic generation pre-checks).
pub(super) struct CatalogState {
    listed_gen: AtomicU64,
    failed_gen: AtomicU64,
    has_facts: AtomicBool,
    epoch: AtomicU64,
    inner: RwLock<ToolCatalog>,
}

impl Default for CatalogState {
    fn default() -> Self {
        Self {
            listed_gen: AtomicU64::new(NO_GEN),
            failed_gen: AtomicU64::new(NO_GEN),
            has_facts: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            inner: RwLock::new(ToolCatalog::default()),
        }
    }
}

impl CatalogState {
    pub(super) fn read(&self) -> parking_lot::RwLockReadGuard<'_, ToolCatalog> {
        self.inner.read()
    }

    pub(super) fn write_with<R>(&self, f: impl FnOnce(&mut ToolCatalog) -> R) -> R {
        let mut catalog = self.inner.write();
        let out = f(&mut catalog);
        self.listed_gen
            .store(catalog.listed.unwrap_or(NO_GEN), Ordering::Release);
        self.failed_gen
            .store(catalog.failed.unwrap_or(NO_GEN), Ordering::Release);
        self.has_facts
            .store(!catalog.facts.is_empty(), Ordering::Release);
        self.epoch.store(catalog.epoch, Ordering::Release);
        out
    }

    pub(super) fn has_facts(&self) -> bool {
        self.has_facts.load(Ordering::Acquire)
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn is_listed_at(&self, generation: u64) -> bool {
        self.listed_gen.load(Ordering::Acquire) == generation
    }

    pub(super) fn needs_refresh(&self, generation: u64) -> bool {
        let listed = self.listed_gen.load(Ordering::Acquire);
        listed != NO_GEN
            && listed != generation
            && self.failed_gen.load(Ordering::Acquire) != generation
    }
}

/// All per-call catalog facts gathered in a single read-lock acquisition.
pub(super) struct ToolCallSnapshot {
    pub(super) mirrors: BTreeMap<String, String>,
    pub(super) epoch: u64,
    #[cfg(feature = "schema-validation")]
    pub(super) generation: u64,
    pub(super) task_support: Option<Option<neutral::TaskSupport>>,
    #[cfg(feature = "schema-validation")]
    pub(super) output_check: Option<(Option<Arc<jsonschema::Validator>>, bool, u64)>,
}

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
    /// What `tools/list` said about `name`'s `taskSupport`, without cloning
    /// the whole [`ToolFacts`] entry.
    pub(super) fn tool_task_support(&self, name: &str) -> Option<Option<neutral::TaskSupport>> {
        if !self.tools.has_facts() {
            return None;
        }
        let catalog = self.tools.read();
        (catalog.generation == self.conn.tools_generation())
            .then(|| catalog.facts.get(name).map(|facts| facts.task_support))
            .flatten()
    }

    /// Gather `x-mcp-header` mirrors, catalog epoch, `taskSupport`, and
    /// compiled output validator for `name` under at most ONE shared read lock
    /// (zero locks when the catalog is empty).
    pub(super) fn tool_call_snapshot(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
    ) -> ToolCallSnapshot {
        let generation = self.conn.tools_generation();
        if !self.tools.has_facts() {
            return ToolCallSnapshot {
                mirrors: BTreeMap::new(),
                epoch: self.tools.epoch(),
                #[cfg(feature = "schema-validation")]
                generation,
                task_support: None,
                #[cfg(feature = "schema-validation")]
                output_check: None,
            };
        }
        let mut mirrors = BTreeMap::new();
        let catalog = self.tools.read();
        let epoch = catalog.epoch;
        let current = catalog.generation == generation;
        let facts = current.then(|| catalog.facts.get(name)).flatten();
        if let Some(facts) = facts {
            for param in &facts.headers {
                let mut value: Option<&Value> = None;
                for (i, segment) in param.path.iter().enumerate() {
                    value = if i == 0 {
                        arguments.get(segment)
                    } else {
                        value.and_then(|v| v.get(segment))
                    };
                }
                if let Some(rendered) = value.and_then(mcp_headers::render_argument) {
                    mirrors.insert(param.header.clone(), mcp_headers::encode_value(&rendered));
                }
            }
        }
        ToolCallSnapshot {
            mirrors,
            epoch,
            #[cfg(feature = "schema-validation")]
            generation,
            task_support: facts.map(|f| f.task_support),
            #[cfg(feature = "schema-validation")]
            output_check: facts.map(|f| (f.output.clone(), f.rechecked, epoch)),
        }
    }

    /// Build `x-mcp-header` mirror values for `name` from `arguments` and
    /// return the catalog epoch observed under the same read-lock acquisition.
    pub(super) fn tool_header_mirrors_and_epoch(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
    ) -> (BTreeMap<String, String>, u64) {
        let snap = self.tool_call_snapshot(name, arguments);
        (snap.mirrors, snap.epoch)
    }

    /// Compiled output validator and `rechecked` flag for `name`, with the
    /// catalog epoch observed when read. Avoids cloning `headers` or the raw
    /// `output_schema` JSON tree on every `tools/call`.
    #[cfg(feature = "schema-validation")]
    pub(super) fn output_validator_at(
        &self,
        name: &str,
    ) -> Option<(Option<Arc<jsonschema::Validator>>, bool, u64)> {
        if !self.tools.has_facts() {
            return None;
        }
        let catalog = self.tools.read();
        let generation = self.conn.tools_generation();
        (catalog.generation == generation)
            .then(|| {
                catalog
                    .facts
                    .get(name)
                    .map(|facts| (facts.output.clone(), facts.rechecked, catalog.epoch))
            })
            .flatten()
    }

    /// Compiled output validator for `name` if still current.
    #[cfg(feature = "schema-validation")]
    pub(super) fn output_validator(&self, name: &str) -> Option<Arc<jsonschema::Validator>> {
        if !self.tools.has_facts() {
            return None;
        }
        let catalog = self.tools.read();
        let generation = self.conn.tools_generation();
        (catalog.generation == generation)
            .then(|| {
                catalog
                    .facts
                    .get(name)
                    .and_then(|facts| facts.output.clone())
            })
            .flatten()
    }

    /// Whether a complete listing finished since the server last said its
    /// tools changed.
    pub(super) fn listed_completely(&self) -> bool {
        self.tools.is_listed_at(self.conn.tools_generation())
    }

    /// Learn the tools again before a call, when what this client knew is out
    /// of date. Only a catalog that was listed completely is relisted: a
    /// client that never listed doesn't start now, and one paging by hand
    /// isn't made to fetch every page behind its back. Until the listing
    /// succeeds, the facts are unknown (no mirrors, no validation).
    pub(super) async fn refresh_stale_tools(&self) {
        let generation = self.conn.tools_generation();
        if !self.tools.needs_refresh(generation) {
            return;
        }
        let stale = |catalog: &ToolCatalog, generation: u64| {
            catalog.listed.is_some_and(|listed| listed != generation)
                && catalog.failed != Some(generation)
        };
        self.relist_tools(stale).await;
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
        if !needed(&self.tools.read(), generation) {
            return false;
        }
        if let Some(cache) = &self.cache {
            cache.forget(request::TOOLS_LIST);
        }
        match self.list_all_tools().await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, "could not learn the server's tools; calls go ahead without them");
                self.tools.write_with(|catalog| {
                    catalog.failed = Some(generation);
                    catalog.epoch += 1;
                });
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
    /// The schema `output` was compiled from (ref-counted so catalog snapshots
    /// never deep-clone JSON schemas).
    #[cfg(feature = "schema-validation")]
    pub(super) output_schema: Option<Arc<Value>>,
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
        let unchanged = previous.filter(|p| {
            p.output_schema
                .as_deref()
                .is_some_and(|prev| tool.output_schema.as_ref() == Some(prev))
        });
        #[cfg(feature = "schema-validation")]
        let rechecked = unchanged.is_some_and(|p| p.rechecked);
        #[cfg(feature = "schema-validation")]
        let unchanged_schema = unchanged.and_then(|p| p.output_schema.clone());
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
        #[cfg(feature = "schema-validation")]
        let output_schema = output
            .as_ref()
            .and_then(|_| unchanged_schema.or_else(|| tool.output_schema.clone().map(Arc::new)));
        Self {
            headers,
            task_support: tool.task_support,
            #[cfg(feature = "schema-validation")]
            output_schema,
            #[cfg(feature = "schema-validation")]
            output,
            #[cfg(feature = "schema-validation")]
            rechecked,
        }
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
    /// Whether `CallOptions` supplied custom non-observability `_meta` keys
    /// (anything other than `progressToken`, `traceparent`, `tracestate`,
    /// `baggage`), which must bypass the SEP-2549 response cache.
    pub(super) custom_meta: bool,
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
            no_timeout: false,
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
