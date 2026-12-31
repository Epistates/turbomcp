//! TurboMCP v4 Tasks extension — `io.modelcontextprotocol/tasks` (SEP-2663).
//!
//! MCP `2026-07-28` moves Tasks out of the core protocol into an
//! **official extension**: a server may answer a `tools/call` with an
//! asynchronous *task handle* ([`wire::CreateTaskResult`],
//! `resultType: "task"`) instead of a final result, and the client polls
//! `tasks/get` / drives input via `tasks/update` / cancels via `tasks/cancel`.
//! This crate re-exports the shared `turbomcp_protocol::ext_tasks` wire types
//! through [`wire`] and plugs into the dispatcher through [`Extension`].
//!
//! ```no_run
//! # use turbomcp_server::{IntoServerBuilder, McpServerCore};
//! # fn install(my_server: impl McpServerCore + turbomcp_server::WithTools) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use turbomcp_ext_tasks::TasksExtension;
//!
//! let dispatcher = my_server
//!     .into_server()
//!     .with_tools()
//!     .with_extension(Arc::new(TasksExtension::new().with_task_tools(["slow_tool"])))
//!     .build();
//! # Ok(())
//! # }
//! ```
//!
//! Core Tasks for the legacy `2025-11-25` path (the different `tasks/list`/
//! `tasks/result` shape, session-scoped) is built into `turbomcp-server` and
//! is unaffected by this extension — the dispatcher serves whichever the
//! negotiated version calls for. Both keep tasks in a
//! [`TaskBackend`], and can share one: pass the
//! same backend to `ServerBuilder::with_task_backend` and
//! [`TasksExtension::with_backend`].
//!
//! ## Capability negotiation (SEP-2663)
//!
//! Task creation is **server-directed**: the client signals support by
//! declaring the extension in its per-request capabilities
//! (`_meta.io.modelcontextprotocol/clientCapabilities.extensions`), and the
//! server decides per request whether to materialize a task. A client that has
//! not declared the extension capability gets `-32021` for `tasks/*` (enforced
//! by the dispatcher before [`TasksExtension::dispatch`]) and is never returned
//! a `CreateTaskResult`. Optional tasks run synchronously for that client.
//! Required tasks return `-32021`.
//!
//! ## Which calls become tasks
//!
//! By default a tool becomes a task when it says it can: `#[tool(task)]`
//! (`Tool::with_task_support`), the same marker that opts it into
//! `2025-11-25` core Tasks. `#[tool(task = "required")]` marks a tool that
//! can only run as a task; a client that hasn't declared the extension gets
//! `-32021` for it rather than a synchronous run. To decide otherwise, name
//! the tools with [`TasksExtension::with_task_tools`] or supply a predicate with
//! [`TasksExtension::with_task_policy`]; either replaces the default for every tool
//! but a required one, which has no synchronous path to fall back to.
//!
//! ## Asking for input before the task exists
//!
//! A tool that needs the client's answers before it can start its long work
//! adds `defer_task` (`Tool::with_deferred_task`). Its call runs
//! synchronously, so `ctx.client.elicit(…)` works over ordinary MRTR rounds,
//! and becomes a task when the handler calls `ctx.task.start()`: that round
//! is answered with `CreateTaskResult`, and the rest of the handler runs as
//! the task. SEP-2663 asks for exactly this order ("resolve all MRTR
//! exchanges synchronously before creating the task").
//!
//! ```ignore
//! #[tool(task = "required", defer_task)]
//! async fn book(&self, ctx: &CallToolContext) -> McpResult<String> {
//!     let name = ask_for_name(ctx).await?; // MRTR rounds: no task yet
//!     ctx.task.start().await;              // `CreateTaskResult` goes out here
//!     reserve(&name).await                 // runs as the task
//! }
//! ```
//!
//! The start is offered to the extension like a fresh call, so the policy
//! above still applies. `start` returns `false`, and the call carries on
//! synchronously, when no task was made.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use turbomcp_core::{
    JsonRpcError, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, RequestContext, RequestId,
};
use turbomcp_protocol::methods::request as method;
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallAugmentRequest, Extension, ExtensionRequest, NewTask, SubscribeOutcome, TaskBackend,
    TaskError, TaskLink, TaskOutcome, TaskOwner, TaskStore,
};

mod render;
mod subs;
pub mod wire;

use subs::TaskSubscriptions;
use wire::{CreateTaskResult, UpdateTaskParams};

/// The extension identifier, advertised under `server/discover`
/// `capabilities.extensions` and declared by clients to opt in.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/tasks";

/// Request methods this extension owns (SEP-2663 §Supported Methods).
const OWNED_METHODS: &[&str] = &[
    method::TASKS_GET,
    method::TASKS_UPDATE,
    method::TASKS_CANCEL,
];

/// Default task retention, in milliseconds (5 minutes): how long a finished
/// task is kept.
pub const DEFAULT_TTL_MS: i64 = 300_000;
/// Default suggested polling interval, in milliseconds.
pub const DEFAULT_POLL_INTERVAL_MS: i64 = 500;

/// The most task ids one `subscriptions/listen` looks up. Ids past it are
/// left out of the acknowledgement, as unknown ones are.
const MAX_LISTEN_TASK_IDS: usize = 256;

/// Decides whether a given `tools/call` should run as a task. Receives the tool
/// name and the request context (identity, capabilities, …).
type TaskDecider = Arc<dyn Fn(&str, &RequestContext) -> bool + Send + Sync>;

/// Custom task id generator for the bundled [`TaskStore`].
type IdGenerator = Arc<dyn Fn() -> String + Send + Sync>;

/// The Tasks extension (`io.modelcontextprotocol/tasks`).
///
/// Register it with `ServerBuilder::with_extension(Arc::new(TasksExtension::new()))`.
#[derive(Clone)]
pub struct TasksExtension {
    store: Arc<dyn TaskBackend>,
    subs: Arc<TaskSubscriptions>,
    taskify: Option<TaskDecider>,
    ttl_ms: Option<i64>,
    max_run_ms: Option<i64>,
    poll_interval_ms: Option<i64>,
    capacity: usize,
    owner_limit: usize,
    max_result_bytes: usize,
    max_total_bytes: usize,
    owner_retention: Option<usize>,
    owner_max_bytes: Option<usize>,
    id_generator: Option<IdGenerator>,
    /// `store` is a caller's backend, with its own limits: the bundled
    /// store's knobs leave it alone.
    custom_backend: bool,
}

impl core::fmt::Debug for TasksExtension {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TasksExtension")
            // The decider is a user closure; whether one is installed is what
            // explains why a call did or did not become a task.
            .field("taskify", &self.taskify.is_some())
            .field("ttl_ms", &self.ttl_ms)
            .field("max_run_ms", &self.max_run_ms)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .finish_non_exhaustive()
    }
}

impl Default for TasksExtension {
    fn default() -> Self {
        Self {
            store: Arc::new(TaskStore::default()),
            subs: Arc::new(TaskSubscriptions::default()),
            taskify: None,
            ttl_ms: Some(DEFAULT_TTL_MS),
            max_run_ms: None,
            poll_interval_ms: Some(DEFAULT_POLL_INTERVAL_MS),
            capacity: TaskStore::DEFAULT_CAPACITY,
            owner_limit: TaskStore::DEFAULT_OWNER_LIMIT,
            max_result_bytes: TaskStore::DEFAULT_MAX_RESULT_BYTES,
            max_total_bytes: TaskStore::DEFAULT_MAX_TOTAL_BYTES,
            owner_retention: None,
            owner_max_bytes: None,
            id_generator: None,
            custom_backend: false,
        }
    }
}

impl TasksExtension {
    /// Create the extension with an empty registry. Tools declared
    /// task-capable become tasks; [`with_task_tools`](Self::with_task_tools) /
    /// [`with_task_policy`](Self::with_task_policy) replace that rule.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Run the named tools as tasks (when the client declared the extension),
    /// plus any tool that can only run as one.
    #[must_use]
    pub fn with_task_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let set: Vec<String> = names.into_iter().map(Into::into).collect();
        self.taskify = Some(Arc::new(move |name: &str, _ctx: &RequestContext| {
            set.iter().any(|n| n == name)
        }));
        self
    }

    /// Decide per call whether to taskify, with full access to the tool name and
    /// request context. Supersedes any prior [`with_task_tools`](Self::with_task_tools).
    /// A tool that can only run as a task is one regardless.
    #[must_use]
    pub fn with_task_policy<F>(mut self, policy: F) -> Self
    where
        F: Fn(&str, &RequestContext) -> bool + Send + Sync + 'static,
    {
        self.taskify = Some(Arc::new(policy));
        self
    }

    /// Override the task time-to-live in milliseconds (`None` ⇒ unlimited).
    /// Default: [`DEFAULT_TTL_MS`].
    ///
    /// The TTL is retention: a finished task is kept for a TTL after it
    /// finishes, then deleted. A running task is never stopped for it (bound
    /// that with [`with_max_run_ms`](Self::with_max_run_ms)); the `ttlMs` it
    /// reports counts from its creation, as the spec has it, so it grows
    /// while the task runs.
    ///
    /// # Panics
    ///
    /// On a TTL that is not positive: only `None` means unlimited, and zero or
    /// less would delete every task the moment it finished.
    #[must_use]
    pub fn with_ttl_ms(mut self, ttl_ms: Option<i64>) -> Self {
        assert!(
            ttl_ms.is_none_or(|ms| ms > 0),
            "task TTL must be positive, or None for unlimited"
        );
        self.ttl_ms = ttl_ms;
        self
    }

    /// Stop a task that runs longer than `max_run_ms` milliseconds and mark
    /// it `failed` (`None`, the default: let it run as long as it takes, as
    /// tasks exist for work that takes minutes or hours).
    ///
    /// # Panics
    ///
    /// On a limit that is not positive: only `None` means unlimited, and zero
    /// or less would fail every task the moment it started.
    #[must_use]
    pub fn with_max_run_ms(mut self, max_run_ms: Option<i64>) -> Self {
        assert!(
            max_run_ms.is_none_or(|ms| ms > 0),
            "a task's time limit must be positive, or None for unlimited"
        );
        self.max_run_ms = max_run_ms;
        self
    }

    /// Override the suggested polling interval reported to clients, in
    /// milliseconds. Default: [`DEFAULT_POLL_INTERVAL_MS`]. `None`, or an
    /// interval that isn't positive, leaves the suggestion to the task
    /// backend (the bundled store's is
    /// [`TaskStore::DEFAULT_POLL_INTERVAL_MS`](turbomcp_server::TaskStore::DEFAULT_POLL_INTERVAL_MS)).
    #[must_use]
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: Option<i64>) -> Self {
        self.poll_interval_ms = poll_interval_ms.filter(|ms| *ms > 0);
        self
    }

    /// Bound the number of tasks the bundled registry holds (default: 1024).
    /// When it is full the caller's oldest finished task makes room; when
    /// the caller has none, taskification degrades gracefully: the next
    /// eligible `tools/call` runs synchronously instead of failing, and
    /// another caller's result is kept until its TTL lapses. A
    /// [`with_backend`](Self::with_backend), set before or after, keeps its own limits.
    #[must_use]
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Bound how many tasks one principal may have running at once in the
    /// bundled registry (default: 64), so a single caller cannot take every
    /// slot. Past it, that caller's eligible calls run synchronously. A
    /// [`with_backend`](Self::with_backend), set before or after, keeps its own limits.
    #[must_use]
    pub fn with_owner_limit(mut self, limit: usize) -> Self {
        self.owner_limit = limit;
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Cap serialized payload bytes per task, including errors, status messages,
    /// input requests and keys. See [`TaskStore`] for release and eviction rules.
    /// A [`with_backend`](Self::with_backend), set before or after, keeps its own limits.
    #[must_use]
    pub fn with_max_result_bytes(mut self, bytes: usize) -> Self {
        self.max_result_bytes = bytes;
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Cap the cumulative serialized payload bytes retained across all tasks in
    /// the bundled store. A [`with_backend`](Self::with_backend), set before or
    /// after, keeps its own limits.
    #[must_use]
    pub fn with_max_total_bytes(mut self, bytes: usize) -> Self {
        self.max_total_bytes = bytes;
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Bound settled tasks per account in the bundled registry (default one
    /// eighth of capacity). Enforced when work ends and at creation. See
    /// [`TaskStore::with_owner_retention`](turbomcp_server::TaskStore::with_owner_retention).
    /// A [`with_backend`](Self::with_backend), set before or after, keeps its
    /// own limits.
    #[must_use]
    pub fn with_owner_retention(mut self, tasks: usize) -> Self {
        self.owner_retention = Some(tasks);
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Cap one account's serialized payload across running and settled tasks in
    /// the bundled registry (default: an eighth of the total). See
    /// [`TaskStore::with_owner_max_bytes`](turbomcp_server::TaskStore::with_owner_max_bytes).
    /// A [`with_backend`](Self::with_backend), set before or after, keeps its
    /// own limits.
    #[must_use]
    pub fn with_owner_max_bytes(mut self, bytes: usize) -> Self {
        self.owner_max_bytes = Some(bytes);
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Mint task ids with `ids` instead of random UUIDs in the bundled store.
    /// A [`with_backend`](Self::with_backend), set before or after, keeps its own generator.
    ///
    /// SEP-2663 requires ids with enough entropy that no third party can
    /// enumerate or guess them, and a task whose owner is
    /// `TaskOwner::Anonymous` is shared by every caller without an identity,
    /// so its id is all that keeps one such caller from another's task. Keep
    /// a random part (a UUID v4, say) in every id; never number tasks in
    /// sequence.
    #[must_use]
    pub fn with_id_generator<F>(mut self, ids: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.id_generator = Some(Arc::new(ids));
        if !self.custom_backend {
            self.store = Arc::new(self.bundled_store());
        }
        self
    }

    /// Keep tasks in `backend` instead of the bundled in-memory registry: a
    /// shared store, so any replica can answer for a task, or the same
    /// backend `2025-11-25` core Tasks use
    /// (`ServerBuilder::with_task_backend`), so one registry fronts both
    /// wires. A task's work still runs on the replica that created it.
    #[must_use]
    pub fn with_backend(mut self, backend: Arc<dyn TaskBackend>) -> Self {
        self.store = backend;
        self.custom_backend = true;
        self
    }

    fn bundled_store(&self) -> TaskStore {
        let mut store = TaskStore::default()
            .with_capacity(self.capacity)
            .with_owner_limit(self.owner_limit)
            .with_max_result_bytes(self.max_result_bytes)
            .with_max_total_bytes(self.max_total_bytes);
        if let Some(tasks) = self.owner_retention {
            store = store.with_owner_retention(tasks);
        }
        if let Some(bytes) = self.owner_max_bytes {
            store = store.with_owner_max_bytes(bytes);
        }
        if let Some(ids) = &self.id_generator {
            let ids = Arc::clone(ids);
            store.with_id_generator(move || ids())
        } else {
            store
        }
    }

    /// Whether `name` should run as a task under `ctx`.
    /// With no policy set, a tool declared task-capable (`#[tool(task)]`,
    /// `Tool::with_task_support`) becomes a task; a policy, when set, decides
    /// for the rest. A required tool is always one: declining it would only
    /// turn the call into an error.
    fn should_task(&self, tool: &neutral::Tool, ctx: &RequestContext) -> bool {
        use neutral::TaskSupport::{Optional, Required};
        match (&self.taskify, tool.task_support) {
            (_, Some(Required)) => true,
            (Some(decide), _) => decide(&tool.name, ctx),
            (None, support) => support == Some(Optional),
        }
    }
}

/// Parse the request's `taskId` (`-32602` on an absent/invalid one, SEP-2663
/// §Error Handling) without cloning `params`.
fn parse_task_id(request: &JsonRpcRequest) -> Result<String, JsonRpcError> {
    request
        .params
        .as_ref()
        .and_then(|p| p.get("taskId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid_params("a `taskId` string is required"))
}

/// `-32602` (Invalid params).
fn invalid_params(message: impl Into<String>) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INVALID_PARAMS,
        message: message.into(),
        data: None,
    }
}

/// `tasks/*` for a `taskId` no live task matches (`-32602`, SEP-2663).
fn task_not_found(task_id: &str) -> JsonRpcError {
    invalid_params(format!("unknown task: {task_id}"))
}

/// `-32603` (Internal error).
fn internal(message: impl Into<String>) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INTERNAL_ERROR,
        message: message.into(),
        data: None,
    }
}

/// A backend failure on `tasks/*`: an unknown task is `-32602`, and anything
/// else is the server's problem.
fn task_error(task_id: &str, e: &TaskError) -> JsonRpcError {
    match e {
        TaskError::NotFound => task_not_found(task_id),
        other => {
            tracing::warn!(error = ?other, task = %task_id, "the task backend failed");
            internal("the task store failed")
        }
    }
}

/// Whose tasks a caller's are: theirs by principal, or the shared anonymous
/// bucket.
fn owner(context: &RequestContext) -> TaskOwner {
    TaskOwner::principal(context.identity.principal_key())
}

fn error(id: RequestId, err: JsonRpcError) -> JsonRpcMessage {
    JsonRpcResponse::error(id, err).into()
}

fn ok(id: RequestId, value: serde_json::Value) -> JsonRpcMessage {
    JsonRpcResponse::success(id, value).into()
}

/// The empty `resultType: "complete"` acknowledgement returned by
/// `tasks/update` and `tasks/cancel`.
fn ack(id: RequestId) -> JsonRpcMessage {
    ok(id, json!({ "resultType": wire::RESULT_TYPE_COMPLETE }))
}

#[async_trait]
impl Extension for TasksExtension {
    fn id(&self) -> &'static str {
        EXTENSION_ID
    }

    fn requires_client_declaration(&self) -> bool {
        true
    }

    fn methods(&self) -> &'static [&'static str] {
        OWNED_METHODS
    }

    // With no policy, a tool's own `taskSupport` decides, so any call may be
    // one this extension takes.
    fn augments_calls(&self) -> bool {
        true
    }

    fn notification_topics(&self) -> &'static [&'static str] {
        &[subs::NOTIFICATIONS_TASKS]
    }

    async fn on_subscribe(
        &self,
        peer: &turbomcp_service::Peer,
        subscription_id: &turbomcp_core::RequestId,
        notifications: &serde_json::Value,
        client_declared: bool,
        context: &RequestContext,
    ) -> SubscribeOutcome {
        // The Tasks extension owns the `taskIds` filter on `subscriptions/listen`.
        let Some(raw_task_ids) = notifications.get("taskIds") else {
            return SubscribeOutcome::NotApplicable;
        };
        let Some(task_ids) = raw_task_ids.as_array() else {
            return SubscribeOutcome::InvalidParams(
                "`notifications.taskIds` must be an array of task id strings".to_owned(),
            );
        };
        if task_ids.is_empty() {
            return SubscribeOutcome::NotApplicable;
        }
        // Reject non-string entries rather than silently dropping them.
        if task_ids.iter().any(|v| !v.is_string()) {
            return SubscribeOutcome::InvalidParams(
                "`notifications.taskIds` elements must all be strings".to_owned(),
            );
        }
        // SEP-2663: a client requesting task notifications without declaring the
        // extension capability is `-32021`.
        if !client_declared {
            return SubscribeOutcome::MissingCapability;
        }
        // Only the caller's own tasks: another's answers as if it didn't
        // exist. Each id is a store lookup, so one listen looks up at most
        // `MAX_LISTEN_TASK_IDS`, whatever the store holds.
        let owner = owner(context);
        let mut seen = std::collections::HashSet::new();
        let mut ids = Vec::new();
        for id in task_ids.iter().filter_map(serde_json::Value::as_str) {
            if seen.len() == MAX_LISTEN_TASK_IDS {
                break;
            }
            if seen.insert(id) && self.store.get(&owner, id).await.is_ok() {
                ids.push(id.to_owned());
            }
        }
        let ids = self.subs.admissible(peer, subscription_id, ids);
        SubscribeOutcome::Subscribed(json!({ "taskIds": ids }))
    }

    async fn activate(
        &self,
        peer: &turbomcp_service::Peer,
        subscription_id: &turbomcp_core::RequestId,
        accepted: &serde_json::Value,
        context: &RequestContext,
    ) {
        let ids: Vec<String> = accepted
            .get("taskIds")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        self.subs
            .subscribe(peer, subscription_id, &ids, &owner(context));
        // Registered first, then each task's current state to the newly
        // registered subscriber only: a task that changed (or finished) before
        // the subscription was in place would otherwise never be announced to
        // it, while existing subscribers must not receive duplicate snapshots.
        for id in &ids {
            subs::push_status_to(&self.subs, self.store.as_ref(), id, peer, subscription_id).await;
        }
    }

    fn on_unsubscribe(
        &self,
        connection: &turbomcp_core::ConnectionId,
        subscription_id: &turbomcp_core::RequestId,
    ) {
        self.subs.unsubscribe(connection, subscription_id);
    }

    async fn augment_call(&self, augment: CallAugmentRequest) -> Option<JsonRpcMessage> {
        // `CallAugmentRequest` is `#[non_exhaustive]`; take fields by access.
        let request = augment.request;
        let context = augment.context;
        let run = augment.run;
        if !self.should_task(&augment.tool, &context) {
            return None;
        }

        let cancel = run.cancel_token();
        // SEP-2663: a task MUST be durably created before `CreateTaskResult`
        // returns: create it, then spawn the call.
        // Anonymous callers share an owner; their running limit is counted
        // per client address instead, so one can't spend everyone's.
        let new_task = NewTask::new(self.ttl_ms)
            .with_max_run_ms(self.max_run_ms)
            .with_poll_interval_ms(self.poll_interval_ms)
            .with_quota_key(turbomcp_server::quota_key(&context));
        let task = match self
            .store
            .create(&owner(&context), new_task, cancel.clone())
            .await
        {
            Ok(task) => task,
            // Graceful degradation (SEP-2663): no task, so the call runs
            // synchronously.
            Err(e) => {
                tracing::warn!(error = ?e, "no task could be created; running the call inline");
                return None;
            }
        };

        // Bind the call to its task: `ctx.task`, `ctx.progress` and mid-task
        // client input (in-execution `input_required`, answered via
        // `tasks/update`) reach it, and each change it makes is pushed to
        // `subscriptions/listen` subscribers (spec-optional; pollers see it
        // via `tasks/get` regardless).
        let (store, subs) = (Arc::clone(&self.store), Arc::clone(&self.subs));
        run.attach_task(
            TaskLink::new(
                Arc::clone(&self.store),
                task.task_id.clone(),
                cancel.clone(),
            )
            .on_change(move |task_id| {
                let (store, subs) = (Arc::clone(&store), Arc::clone(&subs));
                async move { subs::push_status(&subs, store.as_ref(), &task_id).await }
            }),
        );

        // Serialize the response *before* spawning work so a serialization
        // failure can never return `None` after the task is already running.
        let value = match serde_json::to_value(CreateTaskResult::new(render::task(&task))) {
            Ok(v) => v,
            Err(e) => {
                let failed = turbomcp_core::JsonRpcError {
                    code: turbomcp_core::codes::INTERNAL_ERROR,
                    message: format!("serialize CreateTaskResult: {e}"),
                    data: None,
                };
                // The client never learns the task's id: settle it, so it
                // doesn't hold its owner's running slot until its time limit
                // ends (if it has one).
                cancel.cancel();
                self.store
                    .complete(&task.task_id, TaskOutcome::Error(failed.clone()))
                    .await;
                return Some(error(request.id, failed));
            }
        };
        let store = Arc::clone(&self.store);
        let subs = Arc::clone(&self.subs);
        let store_for_notify = Arc::clone(&store);
        let task_id = task.task_id.clone();
        let task_id_for_log = task_id.clone();
        // A tool-level `isError: true` is still a `completed` task here,
        // unlike on `2025-11-25`.
        turbomcp_server::TaskWork::new(store, task_id, cancel)
            .with_max_run_ms(self.max_run_ms)
            .with_cancellation_grace(run.cancellation_grace())
            .spawn(
            run.run(),
            move |out| match out {
                Ok(Ok(result)) => TaskOutcome::Completed(result),
                Ok(Err(err)) => TaskOutcome::Error(err),
                Err(panic) => {
                    tracing::error!(panic, task = %task_id_for_log, "task handler panicked");
                    TaskOutcome::Error(turbomcp_core::JsonRpcError {
                        code: turbomcp_core::codes::INTERNAL_ERROR,
                        message: "handler panicked".to_owned(),
                        data: None,
                    })
                }
            },
            move |id| async move { subs::push_status(&subs, store_for_notify.as_ref(), &id).await },
        );

        Some(ok(request.id, value))
    }

    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        let ExtensionRequest {
            request, context, ..
        } = request;
        let id = request.id.clone();

        let task_id = match parse_task_id(&request) {
            Ok(t) => t,
            Err(e) => return error(id, e),
        };

        let owner = owner(&context);
        match request.method.as_str() {
            method::TASKS_GET => match self.store.get(&owner, &task_id).await {
                Ok(snapshot) => match serde_json::to_value(render::detailed(snapshot)) {
                    Ok(value) => ok(id, value),
                    Err(e) => error(id, internal(format!("serialize task: {e}"))),
                },
                Err(e) => error(id, task_error(&task_id, &e)),
            },
            // `tasks/cancel` acks unconditionally for a known task (cooperative,
            // eventually consistent); unknown ⇒ `-32602` (SHOULD).
            method::TASKS_CANCEL => match self.store.cancel(&owner, &task_id).await {
                Ok(_) => {
                    subs::push_status(&self.subs, self.store.as_ref(), &task_id).await;
                    ack(id)
                }
                Err(TaskError::AlreadyTerminal) => ack(id),
                Err(e) => error(id, task_error(&task_id, &e)),
            },
            // `tasks/update` delivers `inputResponses` to the awaiting
            // handler. Responses for keys that aren't currently outstanding —
            // never issued, already answered, superseded — are ignored, and a
            // partial set is accepted (spec). The empty ack MAY precede the
            // observable status change (eventual consistency); here delivery
            // is synchronous, which is strictly stronger.
            method::TASKS_UPDATE => {
                // `inputResponses` is required: a malformed update is an
                // error, not an empty answer acknowledged as delivered.
                let parsed = request.params.as_ref().map(UpdateTaskParams::deserialize);
                let responses = match parsed {
                    Some(Ok(p)) => p.input_responses,
                    Some(Err(e)) => {
                        return error(
                            id,
                            JsonRpcError {
                                code: turbomcp_core::codes::INVALID_PARAMS,
                                message: format!("invalid tasks/update params: {e}"),
                                data: None,
                            },
                        );
                    }
                    None => {
                        return error(
                            id,
                            JsonRpcError {
                                code: turbomcp_core::codes::INVALID_PARAMS,
                                message: "tasks/update requires inputResponses".to_owned(),
                                data: None,
                            },
                        );
                    }
                };
                match self.store.provide_input(&owner, &task_id, &responses).await {
                    Ok(changed) => {
                        if changed {
                            // Announce the flip back to `working`.
                            subs::push_status(&self.subs, self.store.as_ref(), &task_id).await;
                        }
                        ack(id)
                    }
                    Err(e) => error(id, task_error(&task_id, &e)),
                }
            }
            // The dispatcher only routes our declared methods here.
            other => error(
                id,
                JsonRpcError {
                    code: turbomcp_core::codes::METHOD_NOT_FOUND,
                    message: format!("method not found: {other}"),
                    data: None,
                },
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_task_id_validates_shape_without_cloning() {
        let req = |params| JsonRpcRequest::new(1, method::TASKS_GET, params);
        assert_eq!(
            parse_task_id(&req(Some(json!({ "taskId": "task-123" })))).unwrap(),
            "task-123"
        );
        for bad in [
            None,
            Some(json!(null)),
            Some(json!([])),
            Some(json!("task-123")),
            Some(json!({})),
            Some(json!({ "taskId": 42 })),
            Some(json!({ "taskId": null })),
        ] {
            let err = parse_task_id(&req(bad)).unwrap_err();
            assert_eq!(err.code, turbomcp_core::codes::INVALID_PARAMS);
        }
    }
}
