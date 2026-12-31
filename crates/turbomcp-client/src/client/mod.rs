//! The typed, version-negotiated MCP client.
//!
//! [`Client`] wraps a raw [`Connection`] with everything a protocol-aware client
//! needs: it runs the `initialize` / `server/discover` handshake, remembers the
//! negotiated [`ProtocolVersion`], stamps the modern `_meta` envelope onto every
//! outbound request, and decodes results from the negotiated version's wire
//! shape into version-stable [`neutral`] types.
//!
//! Build one with [`ClientBuilder`]:
//!
//! ```no_run
//! # async fn f(transport: impl turbomcp_service::Transport) -> turbomcp_client::ClientResult<()> {
//! use turbomcp_client::ClientBuilder;
//! let client = ClientBuilder::new("my-client", "1.0.0").connect(transport).await?;
//! let tools = client.list_tools().await?;
//! # Ok(()) }
//! ```

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use turbomcp_core::meta::keys;
use turbomcp_core::{Extensions, Implementation, LogLevel, ProtocolVersion, codes};
use turbomcp_protocol::methods::{notification, request};
use turbomcp_protocol::neutral;
use turbomcp_protocol::v2025_11_25::types as legacy;
use turbomcp_protocol::v2026_07_28::types as v0728;
use turbomcp_service::spi::mcp_headers::{self, header_params_from_schema};
use turbomcp_service::{ParamHeaders, Transport, WireVersion};

use crate::cache::ResponseCache;
use crate::connection::{Connection, Wait};
use crate::error::{ClientError, ClientResult, PaginationFailure};
use crate::handler::{
    ClientHandlers, ElicitationHandler, HandlerContext, NotificationHandler, RootsHandler,
    SamplingHandler, dispatch_server_request,
};
use crate::options::CallOptions;
use crate::progress::Registration;
use crate::subscription::Subscription;
use crate::task::{Detached, TaskInfo, TaskPage, ToolTask};

/// Cap on MRTR re-issue rounds — a guard against a server that keeps answering
/// `input_required` forever.
const MAX_MRTR_ROUNDS: usize = 16;

/// The most `inputRequests` one MRTR round may carry. Each starts a handler
/// (a person, a model) and they run at once, so without a cap one result
/// could start any number; the connection caps what servers ask outside
/// MRTR the same way.
const MAX_INPUT_REQUESTS: usize = 64;

/// Cap on pages the `list_all_*` helpers will follow — a guard against a
/// server whose `nextCursor` never terminates. Set far above any real catalog
/// (even at one item per page) so it only ever trips on a broken server.
const MAX_LIST_PAGES: usize = 10_000;

/// Cap on the inputs one task may ask this client for over its life.
const MAX_TASK_INPUTS: usize = 1024;

/// How long to wait before polling a task again: the server's interval,
/// but never past the task's TTL, which was only checked between waits (a
/// huge `pollInterval` slept through it).
fn until_next_poll(
    interval_ms: u64,
    ttl: Option<Duration>,
    first_seen: std::time::Instant,
) -> Duration {
    let interval = Duration::from_millis(interval_ms);
    match ttl {
        Some(ttl) => interval.min(ttl.saturating_sub(first_seen.elapsed())),
        None => interval,
    }
}

/// Cap on the items the `list_all_*` helpers collect. A server minting new
/// cursors could otherwise fill memory up to the page cap times the frame
/// size; past this, page with the single-page methods instead.
const MAX_LIST_ITEMS: usize = 100_000;

/// `resultType: "task"` marks a `CreateTaskResult` (SEP-2663).
pub(crate) const RESULT_TYPE_TASK: &str = turbomcp_protocol::ext_tasks::RESULT_TYPE_TASK;

/// The Tasks extension's identifier (SEP-2663).
const TASKS_EXTENSION: &str = turbomcp_protocol::ext_tasks::EXTENSION_ID;

/// The most `tasks/cancel` requests in flight for abandoned tasks.
const MAX_ABANDONED_CANCELS: usize = 64;
/// Poll cadence when the server suggests none, and the floor applied to a
/// server-suggested `pollIntervalMs` (protects the server from a zero value).
const DEFAULT_TASK_POLL_MS: u64 = 500;
const MIN_TASK_POLL_MS: u64 = 10;

/// What replaced per-resource subscriptions in `2026-07-28`.
const LISTEN_INSTEAD: &str =
    "use `listen` with `SubscriptionFilter::with_resource` on this revision";

/// Methods safe to re-issue after their response stream was lost: they change
/// nothing on the server. `tools/call` is not among them — re-running a tool
/// could repeat its side effect — so its caller sees the error instead.
const REISSUABLE: &[&str] = &[
    request::TOOLS_LIST,
    request::RESOURCES_LIST,
    request::RESOURCES_TEMPLATES_LIST,
    request::RESOURCES_READ,
    request::PROMPTS_LIST,
    request::PROMPTS_GET,
    request::COMPLETION_COMPLETE,
    request::DISCOVER,
    request::TASKS_GET,
];

/// The requests a `2026-07-28` server may answer with `input_required`.
const MRTR_METHODS: &[&str] = &[
    request::TOOLS_CALL,
    request::RESOURCES_READ,
    request::PROMPTS_GET,
];

/// How long [`ConnectMode::Auto`] waits for its `server/discover` probe (or the
/// request timeout, if shorter) before concluding the server is legacy.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

mod builder;
mod catalog;
mod raw;
mod requests;
mod tasks;

pub use builder::{ClientBuilder, ConnectMode};
use catalog::{CatalogState, Prepared, ToolCallSnapshot, ToolFacts};
pub use raw::RawRequest;
pub use requests::{
    CallToolAsRequest, CallToolRequest, CompleteRequest, GetPromptRequest, ListPromptsRequest,
    ListResourceTemplatesRequest, ListResourcesRequest, ListToolsRequest, ReadResourceRequest,
};
use tasks::{created_task, list_params};
pub(crate) use tasks::{value_as_i64, value_as_u64};

/// A connected, version-negotiated MCP client.
///
/// Cheaply [`Clone`]able (clones share the connection). All methods speak
/// version-stable [`neutral`] types; the client handles version stamping and
/// wire decoding internally, so calling code never branches on the protocol
/// version.
#[derive(Clone)]
pub struct Client {
    conn: Connection,
    version: ProtocolVersion,
    server_info: Option<Implementation>,
    server_capabilities: Value,
    capabilities: neutral::ServerCapabilities,
    instructions: Option<String>,
    request_meta: Map<String, Value>,
    /// Pre-built `Value::Object(request_meta)` for fast-path `_meta` stamping.
    request_meta_value: Value,
    wire_facts: Extensions,
    handler: ClientHandlers,
    /// Tool name → what `list_tools` last said about it: the `x-mcp-header`
    /// mirrors, its `taskSupport`, and its compiled `outputSchema`. Consulted
    /// on every `call_tool`.
    tools: Arc<CatalogState>,
    /// Held while the client lists tools on its own, so callers that need
    /// the catalog at once share one listing.
    relisting: Arc<tokio::sync::Mutex<()>>,
    /// Bounds the `tasks/cancel` requests sent for abandoned tasks, which go
    /// out on tasks of their own (see `CancelTaskOnDrop`).
    abandoned: Arc<tokio::sync::Semaphore>,
    /// The SEP-2549 response cache (`None` = disabled at build time). Shared
    /// with the connection actor, which invalidates on notifications.
    cache: Option<Arc<ResponseCache>>,
    /// Leave out list items that don't decode ([`ClientBuilder::with_lenient_lists`]).
    lenient_lists: bool,
    /// Leave out tool result content blocks that don't decode
    /// ([`ClientBuilder::with_lenient_tool_results`]).
    lenient_tool_results: bool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `request_meta` is deliberately absent: it carries this client's
        // declared capabilities and whatever `_meta` the caller stamped, which
        // is the one field here that could hold something sensitive.
        f.debug_struct("Client")
            .field("version", &self.version)
            .field("server_info", &self.server_info)
            .field("server_capabilities", &self.capabilities)
            .field("instructions", &self.instructions)
            .field("handler", &self.handler)
            .field("response_cache", &self.cache.is_some())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// The protocol version negotiated at connect time.
    #[must_use]
    pub fn protocol_version(&self) -> &ProtocolVersion {
        &self.version
    }

    /// The server's advertised identity, if it provided one.
    #[must_use]
    pub fn server_info(&self) -> Option<&Implementation> {
        self.server_info.as_ref()
    }

    /// What the server declared it offers. [`server_supports`](Self::server_supports)
    /// asks about any dotted path, including ones this type doesn't name.
    #[must_use]
    pub fn server_capabilities(&self) -> &neutral::ServerCapabilities {
        &self.capabilities
    }

    /// The server's optional usage instructions.
    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    /// Whether the server declared `capability`, which may name a
    /// sub-capability with a dotted path (`resources.subscribe`,
    /// `tools.listChanged`).
    ///
    /// A sub-capability is a boolean on the wire, so "declared" means present
    /// and not literally `false`: a server answering `{"subscribe": false}` has
    /// said no, and reading that as yes is how a client ends up calling a
    /// method the server will refuse.
    #[must_use]
    pub fn server_supports(&self, capability: &str) -> bool {
        capability
            .split('.')
            .try_fold(&self.server_capabilities, |node, segment| node.get(segment))
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    }

    /// Whether this connection must mirror `x-mcp-header`-annotated
    /// arguments into HTTP `Mcp-Param-*` headers.
    ///
    /// True only on the stateless revision over Streamable HTTP. Clients on
    /// other transports may ignore the annotation.
    #[must_use]
    pub fn mirrors_param_headers(&self) -> bool {
        self.version.is_stateless() && self.conn.carries_headers()
    }

    /// Refuse a call the server never advertised, before it goes on the wire.
    ///
    /// "Servers that support tools MUST declare the `tools` capability" — and
    /// the same for prompts, resources, completions and logging. Failing here
    /// names the missing capability instead of surfacing whatever the server
    /// happens to answer, which for an undeclared feature is usually a bare
    /// `-32601` that says nothing about why.
    fn require_server_capability(&self, capability: &str, method: &str) -> ClientResult<()> {
        if self.server_supports(capability) {
            return Ok(());
        }
        Err(ClientError::CapabilityMissing {
            capability: capability.to_owned(),
            method: method.to_owned(),
        })
    }

    /// Refuse a method the stateless revision removed, naming what replaced it.
    ///
    /// Sending it anyway only earns a `-32601` that doesn't say why. Every
    /// typed method that exists on one side of the `2026-07-28` line follows
    /// this rule; [`request`](Self::request) is the way around it.
    fn require_stateful(&self, method: &str, instead: &str) -> ClientResult<()> {
        if !self.version.is_stateless() {
            return Ok(());
        }
        Err(ClientError::Unsupported {
            method: method.to_owned(),
            revision: self.version.clone(),
            instead: instead.to_owned(),
        })
    }

    /// Refuse a method that only exists from `2026-07-28` on, naming the
    /// older equivalent.
    fn require_stateless(&self, method: &str, instead: &str) -> ClientResult<()> {
        if self.version.is_stateless() {
            return Ok(());
        }
        Err(ClientError::Unsupported {
            method: method.to_owned(),
            revision: self.version.clone(),
            instead: format!("it arrived in 2026-07-28; {instead}"),
        })
    }

    /// The underlying raw connection, for advanced/escape-hatch use.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Liveness check (`ping`).
    ///
    /// **`2025-11-25` and earlier only.** `2026-07-28` removed the method: the
    /// stateless model has no session to keep alive, so there is nothing for a
    /// ping to prove that the next real request would not. Calling it on that
    /// wire is a client bug, not a server error, so it fails locally rather
    /// than sending a request the server must answer `404`/`-32601`.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] on the stateless wire; otherwise
    /// propagates connection failure.
    pub async fn ping(&self) -> ClientResult<()> {
        self.require_stateful(
            request::PING,
            "the next real request proves liveness just as well",
        )?;
        // Routed through `versioned_request` so the HTTP transport can stamp
        // the required `MCP-Protocol-Version` header on the POST.
        let v = self.versioned_request(request::PING, Map::new()).await?;
        self.expect_empty_result(request::PING, v)
    }

    /// Issue a raw request for `method` with `params`, stamped with the
    /// negotiated protocol version and this client's declared capabilities
    /// (the same envelope the typed methods use). The escape hatch for methods
    /// the typed API doesn't model — notably extension methods such as the
    /// Tasks extension's `tasks/get`/`tasks/update`/`tasks/cancel`
    /// (SEP-2663). Returns the raw result `Value`.
    ///
    /// # Errors
    /// Propagates RPC failures (the server's JSON-RPC error).
    pub async fn request(&self, method: &str, params: Map<String, Value>) -> ClientResult<Value> {
        self.versioned_request(method, params).await
    }

    /// Start a raw request with control over its transport facts and wait
    /// behavior.
    ///
    /// This is the extension escape hatch: the request still receives the
    /// negotiated version envelope, but the caller can attach facts such as
    /// `ParamHeaders` and can disable the default request timeout for a
    /// long-lived request (`events/stream`). The id is minted immediately so
    /// a caller can route server messages before the request goes out.
    pub fn raw_request(&self, method: impl Into<String>, params: Map<String, Value>) -> RawRequest {
        RawRequest::new(self.clone(), method.into(), params)
    }

    /// Send a notification of your own (an extension's, say): the
    /// fire-and-forget counterpart of [`request`](Self::request). `params`
    /// go as given; `None` sends none.
    ///
    /// # Errors
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn notify(
        &self,
        method: &str,
        params: Option<Map<String, Value>>,
    ) -> ClientResult<()> {
        self.conn.notify(method, params.map(Value::Object)).await
    }

    /// Close the shared connection and wait for transport cleanup.
    pub async fn close(&self) {
        self.conn.close().await;
    }

    /// Whether the connection has ended: the server went away (a stdio
    /// server exited, a stream closed for good), or it was
    /// [closed](Self::close). Every request fails with
    /// [`ClientError::Closed`] from then on.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    /// Resolves once the connection has ended (see
    /// [`is_closed`](Self::is_closed)).
    pub async fn closed(&self) {
        self.conn.closed().await;
    }

    /// Drop every cached response (see
    /// [`ClientBuilder::with_response_cache`]). A no-op when the cache is
    /// disabled. Notifications already invalidate automatically; this is the
    /// manual escape hatch.
    pub fn clear_response_cache(&self) {
        if let Some(cache) = &self.cache {
            cache.clear();
        }
    }

    /// Issue a cacheable request (SEP-2549): serve a fresh cached result when
    /// one exists, otherwise hit the server and store the raw result per its
    /// declared `ttlMs`. `discriminator` distinguishes entries within a
    /// method (the pagination cursor for `*/list`, the URI for
    /// `resources/read`).
    async fn cached_request(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        discriminator: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<Value> {
        let bypass_cache = per.is_some_and(|p| p.custom_meta);
        if !bypass_cache
            && let Some(cache) = &self.cache
            && let Some(hit) = cache.get(method, discriminator)
        {
            return Ok(hit);
        }
        let requested = (!bypass_cache)
            .then(|| self.cache.as_ref().map(|cache| cache.requesting(method)))
            .flatten();
        let wait = match per {
            Some(per) => {
                per.stamp(&mut params);
                per.wait()
            }
            None => Wait::default(),
        };
        let v = match self
            .versioned_request_waiting(method, params, Extensions::new(), wait)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                // A refused cursor: the pages cached beside it may be from a
                // list the server no longer has.
                if let (Some(cache), Some(_), ClientError::Rpc(rpc)) =
                    (&self.cache, discriminator, &e)
                    && rpc.code == turbomcp_core::codes::INVALID_PARAMS
                    && method != request::RESOURCES_READ
                {
                    cache.forget(method);
                }
                if !bypass_cache
                    && is_stale_fallback_error(&e)
                    && let Some(cache) = &self.cache
                    && let Some(stale) = cache.get_stale(method, discriminator)
                {
                    tracing::debug!(method, error = %e, "serving stale cached response after transient failure");
                    return Ok(stale);
                }
                return Err(e);
            }
        };
        if let (Some(cache), Some(requested)) = (&self.cache, requested) {
            cache.store(method, discriminator, &v, requested);
        }
        Ok(v)
    }

    /// Drive `fetch` across every page of a paginated list, concatenating the
    /// items. `fetch` takes the cursor for the page to request (`None` for the
    /// first) and returns that page's items plus its `nextCursor`.
    ///
    /// The cursor is opaque and server-chosen, so following it is unbounded by
    /// construction. Three guards keep a broken or hostile server from spinning
    /// this loop forever or filling memory: a `nextCursor` this listing already
    /// followed is not advancing (a server alternating two cursors used to get
    /// past a check against the last one only), [`MAX_LIST_PAGES`] caps the
    /// pages and [`MAX_LIST_ITEMS`] the items. All fail loudly rather than
    /// silently returning a partial list — a truncated result that looks
    /// complete is the failure mode these helpers exist to prevent.
    ///
    /// An *empty* `nextCursor` is followed like any other. "Clients MUST treat
    /// cursors as opaque tokens: don't make assumptions about cursor format" —
    /// refusing `""` is exactly such an assumption, and it broke every
    /// `list_all_*` call against a server that mints one. A cursor that is
    /// empty *and* non-advancing is still caught, one page later, by the
    /// repeat guard.
    async fn collect_pages<T, F, Fut>(&self, method: &str, mut fetch: F) -> ClientResult<Vec<T>>
    where
        F: FnMut(Option<String>) -> Fut,
        Fut: Future<Output = ClientResult<(Vec<T>, Option<String>)>>,
    {
        // Digests of the cursors followed: a repeat is caught without keeping
        // every (server-sized) cursor.
        let digest = |cursor: &str| {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one(cursor)
        };
        let mut followed = std::collections::HashSet::new();
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let (page, next) = fetch(cursor.clone()).await?;
            items.extend(page);
            if items.len() > MAX_LIST_ITEMS {
                return Err(ClientError::Pagination {
                    method: method.to_owned(),
                    limit: MAX_LIST_ITEMS,
                    kind: PaginationFailure::ItemLimitExceeded,
                });
            }
            match next {
                None => return Ok(items),
                Some(next) if !followed.insert(digest(&next)) => {
                    return Err(ClientError::Pagination {
                        method: method.to_owned(),
                        limit: MAX_LIST_PAGES,
                        kind: PaginationFailure::CursorDidNotAdvance,
                    });
                }
                Some(next) => cursor = Some(next),
            }
        }
        Err(ClientError::Pagination {
            method: method.to_owned(),
            limit: MAX_LIST_PAGES,
            kind: PaginationFailure::PageLimitExceeded,
        })
    }

    /// List one page of the server's tools.
    ///
    /// # Errors
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `tools`; otherwise propagates RPC and decode failures.
    pub fn list_tools(&self) -> ListToolsRequest<'_> {
        ListToolsRequest::new(self)
    }

    async fn list_tools_inner(
        &self,
        cursor: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::ListToolsResult> {
        self.require_server_capability("tools", request::TOOLS_LIST)?;
        // Stamped before asking: a change announced while the list is in
        // flight leaves what it says already out of date.
        let generation = self.conn.tools_generation();
        let mut result = self.tools_page(cursor, per).await?;
        // Snapshot previous compiled schemas under the lock, then validate
        // headers and compile any changed schemas *outside* the lock so slow
        // schema compilation never blocks concurrent tool calls.
        let reset = cursor.is_none();
        let prev_snapshot: HashMap<String, ToolFacts> = {
            let catalog = self.tools.read();
            if reset || catalog.generation != generation {
                catalog.facts.clone()
            } else {
                catalog.previous.clone()
            }
        };
        let (learned, rejected) =
            self.learn_tools(std::mem::take(&mut result.tools), &prev_snapshot);
        self.tools.write_with(|catalog| {
            if reset || catalog.generation != generation {
                catalog.previous = std::mem::take(&mut catalog.facts);
            }
            catalog.generation = generation;
            catalog.epoch += 1;
            // A first page with no next one is the whole catalog; a first page
            // with more after it leaves the facts partial until the caller (who
            // is paging by hand) says otherwise.
            if reset {
                catalog.listed = result.next_cursor.is_none().then_some(generation);
            }
            for name in rejected {
                catalog.facts.remove(&name);
            }
            for (tool, facts) in learned {
                catalog.facts.insert(tool.name.clone(), facts);
                result.tools.push(tool);
            }
        });
        Ok(result)
    }

    /// One `tools/list` page, decoded.
    async fn tools_page(
        &self,
        cursor: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::ListToolsResult> {
        let v = self
            .cached_request(request::TOOLS_LIST, list_params(cursor), cursor, per)
            .await?;
        self.decode_list::<v0728::ListToolsResult, legacy::ListToolsResult, v0728::Tool, legacy::Tool, _>(
            v,
            request::TOOLS_LIST,
            "tools",
        )
    }

    /// What a page of tools teaches: each tool kept with its facts, and the
    /// names of the tools left out.
    ///
    /// `x-mcp-header` exists on 2026-07-28 Streamable HTTP only: "Clients
    /// using other transports (e.g., stdio) MAY ignore `x-mcp-header`
    /// annotations entirely", and earlier revisions never defined it. Where
    /// it applies, a tool whose annotations break the constraints MUST be
    /// excluded (with a warning) so one bad definition doesn't block the
    /// rest. Applying that everywhere dropped perfectly good tools over
    /// stdio.
    fn learn_tools(
        &self,
        tools: Vec<neutral::Tool>,
        previous: &HashMap<String, ToolFacts>,
    ) -> (Vec<(neutral::Tool, ToolFacts)>, Vec<String>) {
        let mirrors_headers = self.version.is_stateless() && self.conn.carries_headers();
        let mut learned = Vec::with_capacity(tools.len());
        let mut rejected = Vec::new();
        for tool in tools {
            let headers = if mirrors_headers {
                match header_params_from_schema(&tool.input_schema) {
                    Ok(headers) => headers,
                    Err(reason) => {
                        tracing::warn!(
                            tool = %tool.name,
                            %reason,
                            "rejecting tool definition: invalid x-mcp-header annotation"
                        );
                        rejected.push(tool.name);
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            let facts = ToolFacts::learn(&tool, headers, previous.get(&tool.name));
            learned.push((tool, facts));
        }
        (learned, rejected)
    }

    /// Every tool the server offers, following pagination to the last page.
    ///
    /// Prefer this to [`list_tools`](Self::list_tools) unless you are driving
    /// the cursor yourself: a paginating server answers `list_tools()`
    /// with only the *first* page, which is easy to mistake for the whole set.
    ///
    /// # Errors
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `tools`, or [`ClientError::Pagination`] if its cursor doesn't advance;
    /// otherwise propagates RPC and decode failures.
    pub async fn list_all_tools(&self) -> ClientResult<Vec<neutral::Tool>> {
        self.require_server_capability("tools", request::TOOLS_LIST)?;
        let generation = self.conn.tools_generation();
        let prev_snapshot: HashMap<String, ToolFacts> = self.tools.read().facts.clone();
        let pairs = self
            .collect_pages(request::TOOLS_LIST, |cursor| {
                let prev_snapshot = &prev_snapshot;
                async move {
                    let page = self.tools_page(cursor.as_deref(), None).await?;
                    let (learned, _) = self.learn_tools(page.tools, prev_snapshot);
                    Ok((learned, page.next_cursor))
                }
            })
            .await?;
        let mut staged = HashMap::with_capacity(pairs.len());
        let mut tools = Vec::with_capacity(pairs.len());
        for (tool, facts) in pairs {
            staged.insert(tool.name.clone(), facts);
            tools.push(tool);
        }
        // Swap the complete catalog atomically under one write-lock acquisition
        // so concurrent callers never observe a half-populated catalog.
        self.tools.write_with(|catalog| {
            catalog.previous = std::mem::replace(&mut catalog.facts, staged);
            catalog.generation = generation;
            catalog.listed = Some(generation);
            catalog.failed = None;
            catalog.epoch += 1;
        });
        Ok(tools)
    }

    /// Call a tool by name. `arguments` is anything that serializes to a
    /// JSON object: a `json!({...})` value, a `Map`, or a struct deriving
    /// `Serialize`. `()` (or anything else that serializes to `null`) calls
    /// the tool with no arguments.
    ///
    /// ```no_run
    /// # async fn run(client: turbomcp_client::Client) -> turbomcp_client::ClientResult<()> {
    /// let sum = client
    ///     .call_tool("add")
    ///     .arguments(serde_json::json!({ "a": 2, "b": 3 }))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// [`ClientError::InvalidArguments`] when `arguments` doesn't serialize
    /// to an object, before anything is sent; otherwise RPC and decode
    /// failures. A *tool-level* failure is not an error here: it surfaces as
    /// `CallToolResult { is_error: true }` (see
    /// [`call_tool_as`](Self::call_tool_as) for one that is).
    pub fn call_tool(&self, name: impl Into<String>) -> CallToolRequest<'_> {
        CallToolRequest::new(self, name.into())
    }

    /// Call a tool and read its structured result as `T`: the typed half of
    /// a tool that returns `Json<T>` and declares an `outputSchema`.
    ///
    /// ```no_run
    /// # async fn run(client: turbomcp_client::Client) -> turbomcp_client::ClientResult<()> {
    /// #[derive(serde::Deserialize)]
    /// struct Stats { count: u64 }
    ///
    /// let stats: Stats = client.call_tool_as("stats").arguments(()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// As [`call_tool`](Self::call_tool), and also
    /// [`ClientError::ToolError`] when the tool reports a failure
    /// (`isError`), carrying the result, and [`ClientError::Decode`] when the
    /// result has no `structuredContent` or it doesn't decode as `T`.
    pub fn call_tool_as<T>(&self, name: impl Into<String>) -> CallToolAsRequest<'_, T> {
        CallToolAsRequest::new(self, name.into())
    }

    /// Call a tool requesting task-augmented execution (core Tasks,
    /// `2025-11-25` spec §Creating Tasks). The same as
    /// [`call_tool`](Self::call_tool) with
    /// [`CallOptions::with_task`](CallOptions::with_task).
    ///
    /// On `2025-11-25` the request carries the spec's `task` field when the
    /// spec allows it: the server declared `tasks.requests.tools.call` and the
    /// tool's `execution.taskSupport` is `optional` or `required`. The server
    /// answers a `CreateTaskResult` immediately and this method drives the
    /// lifecycle transparently: it polls `tasks/get` at the server-suggested
    /// cadence, calls `tasks/result` early when the task needs input (the
    /// server delivers that input request on the result's stream), and
    /// returns what the un-augmented call would have. Dropping the future
    /// before the task finishes sends `tasks/cancel`.
    ///
    /// Otherwise "clients MUST NOT attempt to invoke the tool as a task", so
    /// the call goes out plain and behaves exactly like
    /// [`call_tool`](Self::call_tool). If the tool hasn't been listed yet
    /// and the server does take task calls, this lists tools first to learn
    /// its `taskSupport`. (A `required` tool is augmented by every call path,
    /// `call_tool` included.)
    ///
    /// `ttl_ms` requests a retention window for the task and its result; the
    /// server reports (and may clamp) the TTL it actually applied, which also
    /// bounds how long this method will poll.
    ///
    /// On `2026-07-28` task augmentation is server-initiated (the SEP-2663
    /// Tasks *extension*), so no `task` field is sent and this behaves exactly
    /// like [`call_tool`](Self::call_tool), including transparently driving a
    /// `resultType: "task"` answer. `2025-06-18` has no Tasks at all.
    ///
    /// # Errors
    /// Propagates RPC and decode failures. A `failed` task surfaces the
    /// underlying call's JSON-RPC error as [`ClientError::Rpc`]; a `cancelled`
    /// task is [`ClientError::TaskCancelled`]; a task still unfinished at its
    /// server-reported TTL is a [`ClientError::Timeout`].
    pub async fn call_tool_task(
        &self,
        name: impl Into<String>,
        arguments: impl serde::Serialize + Send,
        ttl_ms: Option<i64>,
    ) -> ClientResult<neutral::CallToolResult> {
        self.call_tool(name).arguments(arguments).task(ttl_ms).await
    }

    /// Call a tool and keep the task it becomes instead of waiting on it:
    /// [`Detached::Task`] with a [`ToolTask`] to [`wait`](ToolTask::wait) on,
    /// [`cancel`](ToolTask::cancel), or persist the [`id`](ToolTask::id) of
    /// and [`resume`](Self::resume_task) after a restart. A call that doesn't
    /// become a task comes back as [`Detached::Done`].
    ///
    /// On `2025-11-25` the call asks to run as a task wherever the tool
    /// allows it (with `options`' TTL, if it sets one through
    /// [`CallOptions::with_task`]); on `2026-07-28` the server decides.
    ///
    /// # Errors
    /// As [`call_tool`](Self::call_tool).
    pub async fn call_tool_detached(
        &self,
        name: impl Into<String>,
        arguments: impl serde::Serialize,
        options: &CallOptions,
    ) -> ClientResult<Detached> {
        let name = name.into();
        let arguments = tool_arguments(arguments)?;
        self.run(options, async {
            let task = Some(options.task.flatten());
            let (v, snap) = self
                .call_tool_answer(&name, arguments, options, task)
                .await?;
            match created_task(&v) {
                Some(task_id) => Ok(Detached::Task(Box::new(ToolTask::new(
                    self.clone(),
                    task_id,
                    Some(name.clone()),
                )))),
                None => Ok(Detached::Done(
                    self.settle_tool_call(&name, v, options.input.as_ref(), Some(&snap))
                        .await?,
                )),
            }
        })
        .await
    }

    /// The task `task_id`, to wait on, inspect or cancel: one a
    /// [`call_tool_detached`](Self::call_tool_detached) call became, from
    /// this process or an earlier one. No request goes out until the handle
    /// is used.
    #[must_use]
    pub fn resume_task(&self, task_id: impl Into<String>) -> ToolTask {
        ToolTask::new(self.clone(), task_id.into(), None)
    }

    async fn call_tool_inner(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        options: &CallOptions,
    ) -> ClientResult<neutral::CallToolResult> {
        let (v, snap) = self
            .call_tool_answer(name, arguments, options, options.task)
            .await?;
        self.settle_tool_call(name, v, options.input.as_ref(), Some(&snap))
            .await
    }

    /// Send a `tools/call` and return its first answer: a result, or a task
    /// it became. `task` asks for task augmentation (with an optional TTL)
    /// where the tool allows it.
    async fn call_tool_answer(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        options: &CallOptions,
        task: Option<Option<i64>>,
    ) -> ClientResult<(Value, ToolCallSnapshot)> {
        self.require_server_capability("tools", request::TOOLS_CALL)?;
        self.refresh_stale_tools().await;
        let per = self.prepare(options)?;
        let task_req = task.map(|ttl| match ttl {
            Some(ttl) => json!({ "ttl": ttl }),
            None => json!({}),
        });
        // Gather mirrors, epoch, taskSupport, and output validator in one
        // shared read lock (zero locks when the catalog is empty).
        let snap = self.tool_call_snapshot(name, &arguments);
        let task = self
            .task_augmentation(name, task_req.as_ref(), snap.task_support)
            .await?;
        let epoch = snap.epoch;
        let build_from = |mirrors: BTreeMap<String, String>, arguments: Map<String, Value>| {
            let mut params = Map::new();
            params.insert("name".into(), Value::String(name.to_owned()));
            params.insert("arguments".into(), Value::Object(arguments));
            let mut facts = Extensions::new();
            if !mirrors.is_empty() {
                facts.insert(ParamHeaders(mirrors));
            }
            if let Some(task) = &task {
                params.insert("task".into(), task.clone());
            }
            (params, facts)
        };
        let (params, facts) = build_from(snap.mirrors.clone(), arguments);
        let v = match self
            .mrtr_rounds_with_recovery(request::TOOLS_CALL, params, facts, &per)
            .await
        {
            Err(err) => {
                let (e, original) = *err;
                if self.version == ProtocolVersion::V2026_07_28
                    && e.rpc_code() == Some(codes::HEADER_MISMATCH)
                    && let Some(Value::Object(arguments)) =
                        original.and_then(|mut map| map.remove("arguments"))
                {
                    let code = e.rpc_code().unwrap_or_default();
                    tracing::warn!(
                        tool = %name,
                        code,
                        "HeaderMismatch; refreshing tools/list and retrying once"
                    );
                    self.relist_tools(|catalog, _| catalog.epoch == epoch).await;
                    let (mirrors, _) = self.tool_header_mirrors_and_epoch(name, &arguments);
                    let (params, facts) = build_from(mirrors, arguments);
                    self.mrtr_request_with(request::TOOLS_CALL, params, facts, &per)
                        .await?
                } else {
                    return Err(e);
                }
            }
            Ok((v, _)) => v,
        };
        Ok((v, snap))
    }

    /// The `task` field this call carries, if any (`2025-11-25` §Tool-Level
    /// Negotiation). Three MUSTs decide it:
    ///
    /// - without `tasks.requests.tools.call` in the server's capabilities,
    ///   never augment, "regardless of the `execution.taskSupport` value";
    /// - a tool whose `taskSupport` is absent or `forbidden` is never invoked
    ///   as a task;
    /// - a `required` tool always is, whichever method the caller used.
    ///
    /// `2025-06-18` has no Tasks, and on `2026-07-28` the server decides
    /// (SEP-2663), so neither ever carries the field.
    async fn task_augmentation(
        &self,
        name: &str,
        requested: Option<&Value>,
        prefetched: Option<Option<neutral::TaskSupport>>,
    ) -> ClientResult<Option<Value>> {
        if self.version != ProtocolVersion::V2025_11_25
            || !self.server_supports("tasks.requests.tools.call")
        {
            return Ok(None);
        }
        // Whether this tool takes a task is only knowable from its
        // definition. Learn it once rather than guess: guessing wrong either
        // way is a `-32601` for a tool the server lists.
        // A tool missing from a complete listing that's still current isn't
        // learned by listing again: that cost a full listing on every call.
        // A listing that fails leaves the support unknown, and the call goes
        // out plain rather than failing over a catalog it didn't ask for.
        let support = match prefetched {
            Some(support) => support,
            None if self.listed_completely() => None,
            None => {
                self.relist_tools(|catalog, generation| {
                    catalog.listed != Some(generation) && catalog.failed != Some(generation)
                })
                .await;
                self.tool_task_support(name).flatten()
            }
        };
        Ok(match support {
            Some(neutral::TaskSupport::Required) => {
                Some(requested.cloned().unwrap_or_else(|| json!({})))
            }
            Some(neutral::TaskSupport::Optional) => requested.cloned(),
            Some(neutral::TaskSupport::Forbidden) | None => None,
        })
    }

    /// Settle a `tools/call` answer into its final result value and decode it.
    /// Either wire family may hand back a task instead of the result; both are
    /// driven transparently — use [`task_get`](Self::task_get) /
    /// [`task_cancel`](Self::task_cancel) directly to manage a lifecycle
    /// yourself.
    async fn settle_tool_call(
        &self,
        name: &str,
        mut v: Value,
        input: Option<&ClientHandlers>,
        snapshot: Option<&ToolCallSnapshot>,
    ) -> ClientResult<neutral::CallToolResult> {
        // Draft: a server MAY answer with a task handle instead of the result
        // (`resultType: "task"`, SEP-2663 — only ever sent to clients that
        // declared the Tasks extension capability). Per the SEP's guidance for
        // fixed-shape APIs, drive the polling flow and surface only the final
        // result.
        if v.get("resultType").and_then(Value::as_str) == Some(RESULT_TYPE_TASK) {
            v = self.drive_task(v, true, input).await?;
        }
        // Legacy: a task-augmented call answers `CreateTaskResult { task }`
        // (core Tasks, `2025-11-25`). `content` is required on a real
        // `CallToolResult`, so its absence + a `task` handle is unambiguous.
        else if v.get("content").is_none()
            && let Some(handle) = v.get("task")
            && handle.get("taskId").is_some()
        {
            v = self.drive_legacy_task(handle.clone(), true, input).await?;
        }
        let result = self.decode_tool_result(v)?;
        self.check_output(name, &result, snapshot).await?;
        Ok(result)
    }

    /// Decode a settled tool result, leaving out the content blocks that
    /// don't decode when [`ClientBuilder::with_lenient_tool_results`] is on.
    fn decode_tool_result(&self, v: Value) -> ClientResult<neutral::CallToolResult> {
        if self.lenient_tool_results {
            self.decode_leaving_out::<
                v0728::CallToolResult,
                legacy::CallToolResult,
                v0728::ContentBlock,
                legacy::ContentBlock,
                _,
            >(v, "tools/call", "content")
        } else {
            self.decode::<v0728::CallToolResult, legacy::CallToolResult, _>(v)
        }
    }

    /// Drive task `task_id` to its end without cancelling it if the wait is
    /// dropped ([`ToolTask::wait`]), and decode the tool result.
    pub(crate) async fn wait_task(
        &self,
        task_id: &str,
        tool: Option<&str>,
    ) -> ClientResult<neutral::CallToolResult> {
        let current = self
            .retrying(None, std::time::Instant::now(), || {
                self.task_get_raw(task_id)
            })
            .await?;
        let v = if self.version == ProtocolVersion::V2026_07_28 {
            self.drive_task(current, false, None).await?
        } else {
            self.drive_legacy_task(current, false, None).await?
        };
        let result = self.decode_tool_result(v)?;
        if let Some(tool) = tool {
            self.check_output(tool, &result, None).await?;
        }
        Ok(result)
    }

    /// Hold a successful result to the tool's declared `outputSchema`.
    ///
    /// "Servers MUST provide structured results that conform to this schema"
    /// and "Clients SHOULD validate structured results against this schema."
    /// A result that doesn't is refused here rather than handed to whatever
    /// trusts the schema downstream, which is usually a model. A tool-level
    /// error (`isError`) carries no structured result and is left alone, as
    /// is a tool this client hasn't listed.
    ///
    /// The schema may be stale: a server redeployed with a new one need not
    /// say so (a `2026-07-28` client hears of changes only by asking, and a
    /// stateful server may not declare `listChanged`). So a violation lists
    /// the tools again, once for everyone, and the result is held to what
    /// the server lists now. The tool is not called again: the result is in
    /// hand. A schema that listing again doesn't change is the server's to
    /// fix, and its next violations are refused without a listing.
    async fn check_output(
        &self,
        name: &str,
        result: &neutral::CallToolResult,
        snapshot: Option<&ToolCallSnapshot>,
    ) -> ClientResult<()> {
        #[cfg(not(feature = "schema-validation"))]
        {
            let _ = (name, result, snapshot);
            Ok(())
        }
        #[cfg(feature = "schema-validation")]
        {
            if result.is_error {
                return Ok(());
            }
            let prefetched = snapshot
                .filter(|s| {
                    s.generation == self.conn.tools_generation() && s.epoch == self.tools.epoch()
                })
                .map(|s| s.output_check.clone());
            let entry = match prefetched {
                Some(entry) => entry,
                None => self.output_validator_at(name),
            };
            let Some((validator, rechecked, epoch)) = entry else {
                return Ok(());
            };
            let Some(validator) = validator else {
                return Ok(());
            };
            let Err(violation) = conforms(name, &validator, result) else {
                return Ok(());
            };
            if rechecked {
                return Err(violation);
            }
            self.relist_tools(|catalog, _| catalog.epoch == epoch).await;
            let Some(fresh) = self.output_validator(name) else {
                // No longer listed, or no longer declaring a schema.
                return Ok(());
            };
            if !Arc::ptr_eq(&fresh, &validator) {
                return conforms(name, &fresh, result);
            }
            self.tools.write_with(|catalog| {
                if let Some(facts) = catalog.facts.get_mut(name)
                    && facts
                        .output
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &validator))
                {
                    facts.rechecked = true;
                }
            });
            Err(violation)
        }
    }

    /// List one page of the server's resources.
    ///
    /// # Errors
    /// Propagates RPC and decode failures.
    pub fn list_resources(&self) -> ListResourcesRequest<'_> {
        ListResourcesRequest::new(self)
    }

    async fn list_resources_inner(
        &self,
        cursor: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::ListResourcesResult> {
        self.require_server_capability("resources", request::RESOURCES_LIST)?;
        let v = self
            .cached_request(request::RESOURCES_LIST, list_params(cursor), cursor, per)
            .await?;
        self.decode_list::<
            v0728::ListResourcesResult,
            legacy::ListResourcesResult,
            v0728::Resource,
            legacy::Resource,
            _,
        >(v, request::RESOURCES_LIST, "resources")
    }

    /// Every resource the server offers, following pagination to the last page.
    ///
    /// See [`list_all_tools`](Self::list_all_tools) for why this is usually
    /// the one you want.
    ///
    /// # Errors
    /// Propagates RPC and decode failures, and rejects a server whose cursor
    /// doesn't advance.
    pub async fn list_all_resources(&self) -> ClientResult<Vec<neutral::Resource>> {
        self.collect_pages(request::RESOURCES_LIST, |cursor| async move {
            let page = match cursor {
                Some(cursor) => self.list_resources().cursor(cursor).await?,
                None => self.list_resources().await?,
            };
            Ok((page.resources, page.next_cursor))
        })
        .await
    }

    /// Read a resource by URI.
    ///
    /// # Errors
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `resources`; otherwise propagates RPC and decode failures.
    pub fn read_resource(&self, uri: impl Into<String>) -> ReadResourceRequest<'_> {
        ReadResourceRequest::new(self, uri.into())
    }

    async fn read_resource_inner(
        &self,
        uri: String,
        options: &CallOptions,
    ) -> ClientResult<neutral::ReadResourceResult> {
        self.require_server_capability("resources", request::RESOURCES_READ)?;
        let per = self.prepare(options)?;
        let bypass_cache = per.custom_meta;
        // `resources/read` runs the MRTR loop, so it can't share
        // `cached_request`; the cache wraps the *settled* result (never an
        // `input_required` intermediate). A progress request is still cacheable
        // — the token only decides whether the server narrates on the way.
        if !bypass_cache
            && let Some(cache) = &self.cache
            && let Some(hit) = cache.get(request::RESOURCES_READ, Some(&uri))
        {
            return self.decode::<v0728::ReadResourceResult, legacy::ReadResourceResult, _>(hit);
        }
        let mut params = Map::new();
        params.insert("uri".into(), json!(&uri));
        let requested = (!bypass_cache)
            .then(|| {
                self.cache
                    .as_ref()
                    .map(|cache| cache.requesting(request::RESOURCES_READ))
            })
            .flatten();
        let (v, retried) = match self
            .mrtr_rounds(request::RESOURCES_READ, params, Extensions::new(), &per)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                if !bypass_cache
                    && is_stale_fallback_error(&e)
                    && let Some(cache) = &self.cache
                    && let Some(stale) = cache.get_stale(request::RESOURCES_READ, Some(&uri))
                {
                    tracing::debug!(
                        uri = %uri,
                        error = %e,
                        "serving stale cached resource read after transient failure"
                    );
                    return self
                        .decode::<v0728::ReadResourceResult, legacy::ReadResourceResult, _>(stale);
                }
                return Err(e);
            }
        };
        // A result that answered a retry depended on what this caller was
        // asked and said (or on the server's sealed state): "Results from
        // requests that include `inputResponses` or `requestState` MUST NOT
        // be cached", or the next read of the URI skips the question. Evict
        // any older cached entry for this URI too.
        if let Some(cache) = &self.cache {
            if retried {
                cache.invalidate(request::RESOURCES_READ, Some(&uri));
            } else if let Some(requested) = requested {
                cache.store(request::RESOURCES_READ, Some(&uri), &v, requested);
            }
        }
        self.decode::<v0728::ReadResourceResult, legacy::ReadResourceResult, _>(v)
    }

    /// List one page of the server's resource templates.
    ///
    /// # Errors
    /// Propagates RPC and decode failures.
    pub fn list_resource_templates(&self) -> ListResourceTemplatesRequest<'_> {
        ListResourceTemplatesRequest::new(self)
    }

    async fn list_resource_templates_inner(
        &self,
        cursor: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::ListResourceTemplatesResult> {
        self.require_server_capability("resources", request::RESOURCES_TEMPLATES_LIST)?;
        let v = self
            .cached_request(
                request::RESOURCES_TEMPLATES_LIST,
                list_params(cursor),
                cursor,
                per,
            )
            .await?;
        self.decode_list::<
            v0728::ListResourceTemplatesResult,
            legacy::ListResourceTemplatesResult,
            v0728::ResourceTemplate,
            legacy::ResourceTemplate,
            _,
        >(v, request::RESOURCES_TEMPLATES_LIST, "resourceTemplates")
    }

    /// Every resource template the server offers, following pagination to the
    /// last page.
    ///
    /// See [`list_all_tools`](Self::list_all_tools) for why this is usually
    /// the one you want.
    ///
    /// # Errors
    /// Propagates RPC and decode failures, and rejects a server whose cursor
    /// doesn't advance.
    pub async fn list_all_resource_templates(
        &self,
    ) -> ClientResult<Vec<neutral::ResourceTemplate>> {
        self.collect_pages(request::RESOURCES_TEMPLATES_LIST, |cursor| async move {
            let page = match cursor {
                Some(cursor) => self.list_resource_templates().cursor(cursor).await?,
                None => self.list_resource_templates().await?,
            };
            Ok((page.resource_templates, page.next_cursor))
        })
        .await
    }

    /// List one page of the server's prompts.
    ///
    /// # Errors
    /// Propagates RPC and decode failures.
    pub fn list_prompts(&self) -> ListPromptsRequest<'_> {
        ListPromptsRequest::new(self)
    }

    async fn list_prompts_inner(
        &self,
        cursor: Option<&str>,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::ListPromptsResult> {
        self.require_server_capability("prompts", request::PROMPTS_LIST)?;
        let v = self
            .cached_request(request::PROMPTS_LIST, list_params(cursor), cursor, per)
            .await?;
        self.decode_list::<
            v0728::ListPromptsResult,
            legacy::ListPromptsResult,
            v0728::Prompt,
            legacy::Prompt,
            _,
        >(v, request::PROMPTS_LIST, "prompts")
    }

    /// Every prompt the server offers, following pagination to the last page.
    ///
    /// See [`list_all_tools`](Self::list_all_tools) for why this is usually
    /// the one you want.
    ///
    /// # Errors
    /// Propagates RPC and decode failures, and rejects a server whose cursor
    /// doesn't advance.
    pub async fn list_all_prompts(&self) -> ClientResult<Vec<neutral::Prompt>> {
        self.collect_pages(request::PROMPTS_LIST, |cursor| async move {
            let page = match cursor {
                Some(cursor) => self.list_prompts().cursor(cursor).await?,
                None => self.list_prompts().await?,
            };
            Ok((page.prompts, page.next_cursor))
        })
        .await
    }

    /// Get a prompt by name with optional string arguments.
    ///
    /// # Errors
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `prompts`; otherwise propagates RPC and decode failures.
    pub fn get_prompt(&self, name: impl Into<String>) -> GetPromptRequest<'_> {
        GetPromptRequest::new(self, name.into())
    }

    async fn get_prompt_inner(
        &self,
        name: String,
        arguments: BTreeMap<String, String>,
        options: &CallOptions,
    ) -> ClientResult<neutral::GetPromptResult> {
        self.require_server_capability("prompts", request::PROMPTS_GET)?;
        let per = self.prepare(options)?;
        let mut params = Map::new();
        params.insert("name".into(), json!(name));
        params.insert("arguments".into(), json!(arguments));
        let v = self
            .mrtr_request_with(request::PROMPTS_GET, params, Extensions::new(), &per)
            .await?;
        self.decode::<v0728::GetPromptResult, legacy::GetPromptResult, _>(v)
    }

    /// Ask for completions of a prompt argument or resource-template
    /// variable (`completion/complete`). Put arguments already chosen in
    /// `params.context_arguments`: completing the second argument of a
    /// multi-argument prompt usually depends on the first.
    ///
    /// # Errors
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `completions`; otherwise propagates RPC and decode failures.
    pub fn complete(&self, params: neutral::CompleteParams) -> CompleteRequest<'_> {
        CompleteRequest::new(self, params)
    }

    async fn complete_inner(
        &self,
        params: neutral::CompleteParams,
        per: Option<&Prepared>,
    ) -> ClientResult<neutral::CompleteResult> {
        self.require_server_capability("completions", request::COMPLETION_COMPLETE)?;
        let reference = match &params.reference {
            neutral::CompletionReference::Prompt { name, .. } => {
                json!({ "type": "ref/prompt", "name": name })
            }
            neutral::CompletionReference::ResourceTemplate { uri, .. } => {
                json!({ "type": "ref/resource", "uri": uri })
            }
            other => {
                return Err(ClientError::Unsupported {
                    method: request::COMPLETION_COMPLETE.to_owned(),
                    revision: self.version.clone(),
                    instead: format!("no wire form for completion reference {other:?}"),
                });
            }
        };
        let mut wire = Map::new();
        wire.insert("ref".into(), reference);
        wire.insert(
            "argument".into(),
            json!({ "name": params.argument.name, "value": params.argument.value }),
        );
        if !params.context_arguments.is_empty() {
            wire.insert(
                "context".into(),
                json!({ "arguments": params.context_arguments }),
            );
        }
        let wait = match per {
            Some(per) => {
                per.stamp(&mut wire);
                per.wait()
            }
            None => Wait::default(),
        };
        let v = self
            .versioned_request_waiting(request::COMPLETION_COMPLETE, wire, Extensions::new(), wait)
            .await?;
        self.decode::<v0728::CompleteResult, legacy::CompleteResult, _>(v)
    }
}

/// Whether `result`'s structured content conforms to `validator`, the
/// compiled `outputSchema` of tool `name`.
#[cfg(feature = "schema-validation")]
fn conforms(
    name: &str,
    validator: &jsonschema::Validator,
    result: &neutral::CallToolResult,
) -> ClientResult<()> {
    let violation = |reason: String| ClientError::OutputSchema {
        tool: name.to_owned(),
        reason,
    };
    let structured = result.structured_content.as_ref().ok_or_else(|| {
        violation("the tool declares an outputSchema but returned no structuredContent".into())
    })?;
    validator
        .validate(structured)
        .map_err(|e| violation(e.to_string()))
}

/// A `tools/call`'s `arguments`: what `arguments` serializes to, which must
/// be an object (`null` is no arguments).
fn tool_arguments(arguments: impl serde::Serialize) -> ClientResult<Map<String, Value>> {
    match serde_json::to_value(arguments) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(Value::Null) => Ok(Map::new()),
        Ok(other) => Err(ClientError::InvalidArguments(format!(
            "tool arguments must be a JSON object, not {}",
            json_kind(&other)
        ))),
        Err(e) => Err(ClientError::InvalidArguments(e.to_string())),
    }
}

/// Whether `error` qualifies for `CacheConfig::serve_stale_on_error` fallback:
/// transient transport, timeout, or non-RPC HTTP `5xx` errors only. Never
/// serves stale on `401`/`403`/`4xx`, JSON-RPC errors, decode failures, or
/// caller cancellation.
fn is_stale_fallback_error(error: &ClientError) -> bool {
    match error {
        ClientError::Timeout
        | ClientError::Closed
        | ClientError::StreamLost
        | ClientError::Transport(_) => true,
        ClientError::Http(failure) => failure.rpc.is_none() && (500..600).contains(&failure.status),
        _ => false,
    }
}

/// The JSON type of `value`, for an error message.
pub(super) fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
