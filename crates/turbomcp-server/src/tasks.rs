//! The task registry behind both Tasks front-ends: core `tasks/*` on
//! `2025-11-25`, and the `2026-07-28` Tasks extension (`turbomcp-ext-tasks`).
//!
//! The store is wire-agnostic. Each front-end renders a [`TaskSnapshot`] in
//! its own shape and decides what a [`TaskError`] means on its wire (a full
//! registry is `-32603` on `2025-11-25`, and a synchronous run on
//! `2026-07-28`). One [`TaskBackend`] can serve both: a task's [`TaskOwner`]
//! keeps a session's tasks and a principal's apart.
//!
//! Lifecycle, the same on both wires:
//! - a task begins `working`, may move between `working` and `input_required`,
//!   and reaches `completed`, `failed` or `cancelled` once, never to move
//!   again;
//! - `createdAt`/`lastUpdatedAt` are RFC 3339, and the TTL reported is the one
//!   in force, counted from creation (`None` is unlimited);
//! - a task still running when its time runs out (its TTL, unless the
//!   front-end gave it a [`max_run_ms`](NewTask::max_run_ms) of its own) is
//!   cancelled and marked `failed` with a status message, so its poller
//!   learns what happened; a finished task is kept for one more TTL after
//!   finishing, then deleted ("servers MAY mark a task as `failed` at any
//!   point after the TTL elapses, and subsequently delete it");
//! - one owner can hold only so many running tasks, and keeps only so many
//!   finished ones and so many bytes of their results: past those, its own
//!   oldest finished task makes room. A full registry makes room the same
//!   way, and refuses a new task rather than drop another owner's result
//!   before its TTL lapses. A task whose work goes on after it was cancelled
//!   still runs until the work stops.
//!
//! Every read and write but [`complete`](TaskBackend::complete) and
//! [`request_input`](TaskBackend::request_input), which come from the task's
//! own work, names the owner, and a task another owner holds answers exactly
//! as an unknown one does.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::{oneshot, watch};
use turbomcp_core::{CancellationToken, JsonRpcError, SessionId};

pub use turbomcp_protocol::neutral::TaskStatus;

/// Whose a task is. Only its owner can read, list, cancel or answer it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TaskOwner {
    /// An anonymous `2025-11-25` session. Its tasks end with it
    /// ([`end_session`](TaskBackend::end_session)).
    Session(String),
    /// An authenticated caller, on either revision, by
    /// [`Identity::principal_key`](turbomcp_core::Identity::principal_key).
    /// Tasks are bound to the authorization context, not to a connection, so
    /// on `2025-11-25` they outlive the session that created them: the same
    /// principal reconnecting finds them.
    Principal(String),
    /// An unauthenticated `2026-07-28` caller. With nothing to tell them
    /// apart, anonymous callers share one owner (their running limit is
    /// counted per client address; see [`NewTask::quota_key`]).
    Anonymous,
}

impl TaskOwner {
    /// The owner for a `2026-07-28` caller with this principal key.
    #[must_use]
    pub fn principal(key: Option<String>) -> Self {
        key.map_or(Self::Anonymous, Self::Principal)
    }
}

/// What a front-end asks for when it creates a task.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct NewTask {
    /// The TTL in milliseconds; `None` is unlimited. The front-end has already
    /// applied its own default and bounds. A finished task is kept for this
    /// long after it finishes.
    pub ttl_ms: Option<i64>,
    /// How long the task may run before it is stopped and failed, in
    /// milliseconds; `None` is unlimited. [`NewTask::new`] makes it the TTL.
    pub max_run_ms: Option<i64>,
    /// The polling interval to suggest, in milliseconds; `None`, or one that
    /// isn't positive, leaves it to the backend.
    pub poll_interval_ms: Option<i64>,
    /// Account for running, retention and payload quotas. Defaults to the
    /// owner. Anonymous callers can be grouped by client address.
    pub quota_key: Option<String>,
}

impl NewTask {
    /// A task with this TTL (`None`: unlimited), stopped if it runs past
    /// it, and the backend's polling interval.
    #[must_use]
    pub fn new(ttl_ms: Option<i64>) -> Self {
        Self {
            ttl_ms,
            max_run_ms: ttl_ms,
            poll_interval_ms: None,
            quota_key: None,
        }
    }

    /// Let the task run for `max_run_ms` (`None`: as long as it takes)
    /// rather than its TTL. Its TTL then counts how long it is kept once
    /// finished, and the TTL it reports counts from its creation, as the
    /// spec has it: the time it has run, plus that.
    #[must_use]
    pub fn with_max_run_ms(mut self, max_run_ms: Option<i64>) -> Self {
        self.max_run_ms = max_run_ms;
        self
    }

    /// Charge this task's running slot, retention and payload to `key`.
    #[must_use]
    pub fn with_quota_key(mut self, key: Option<String>) -> Self {
        self.quota_key = key;
        self
    }

    /// Suggest this polling interval instead of the backend's.
    #[must_use]
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: Option<i64>) -> Self {
        self.poll_interval_ms = poll_interval_ms;
        self
    }
}

/// A point-in-time copy of one task's state.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskSnapshot {
    /// The task's unique id.
    pub task_id: String,
    /// Current lifecycle status.
    pub status: TaskStatus,
    /// Optional human-readable status detail.
    pub status_message: Option<String>,
    /// RFC 3339.
    pub created_at: String,
    /// RFC 3339.
    pub last_updated_at: String,
    /// The TTL in force, in milliseconds; `None` is unlimited.
    pub ttl_ms: Option<i64>,
    /// The polling interval to suggest, in milliseconds.
    pub poll_interval_ms: Option<i64>,
    /// The input requests the task is waiting on, by key: empty unless
    /// `input_required`.
    pub input_requests: Map<String, Value>,
    /// How the underlying request ended, once terminal: its result, or the
    /// JSON-RPC error it answered with. A cancelled task's is the
    /// cancellation error.
    pub outcome: Option<Result<Value, JsonRpcError>>,
}

/// Why a task operation failed (each front-end maps it to its wire).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TaskError {
    /// No live task with that id belongs to this owner.
    NotFound,
    /// The task is already terminal (`tasks/cancel`, or input for it).
    AlreadyTerminal,
    /// No slot or retained payload budget is available for this operation.
    CapacityExhausted,
    /// This owner already runs as many tasks as it may: the per-requestor
    /// limit, so one caller cannot starve every other.
    OwnerLimitReached,
    /// A `tasks/list` cursor this backend did not issue.
    InvalidCursor,
    /// The backend could not do it (an out-of-process store that is down, a
    /// task id that is already taken). Treated as an internal error.
    Unavailable(String),
}

/// How a task's underlying request ended.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum TaskOutcome {
    /// It succeeded with this result.
    Completed(Value),
    /// It answered, but the answer is a failure: a `2025-11-25` tool result
    /// with `isError: true`. The task is `failed`, and its outcome is still
    /// exactly this result, as the request itself would have answered.
    /// Build it with [`TaskOutcome::failed_result`].
    #[non_exhaustive]
    FailedResult {
        /// The result.
        result: Value,
        /// Why, for `statusMessage`.
        message: Option<String>,
    },
    /// It failed with this JSON-RPC error; the task is `failed`.
    Error(JsonRpcError),
}

impl TaskOutcome {
    /// The request answered `result`, a failure (`isError: true`), with
    /// `message` for the task's `statusMessage`.
    #[must_use]
    pub fn failed_result(result: Value, message: Option<String>) -> Self {
        Self::FailedResult { result, message }
    }

    /// A task that ran out its time (`max_run_ms`) before it finished:
    /// `failed`.
    #[must_use]
    pub fn expired(max_run_ms: i64) -> Self {
        Self::Error(expired_error(max_run_ms))
    }
}

fn expired_error(max_run_ms: i64) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INTERNAL_ERROR,
        message: format!("the task did not finish within its time limit of {max_run_ms} ms"),
        data: None,
    }
}

/// What an unauthenticated caller's task quotas count against: its
/// address ([`NetworkFacts::client_key`](turbomcp_service::NetworkFacts::client_key)), where the transport knows one
/// (see [`NewTask::quota_key`]). An authenticated caller is its own owner, so
/// `None`.
#[must_use]
pub fn quota_key(ctx: &turbomcp_core::RequestContext) -> Option<String> {
    if ctx.identity.principal_key().is_some() {
        return None;
    }
    ctx.extensions
        .get::<turbomcp_service::NetworkFacts>()
        .and_then(turbomcp_service::NetworkFacts::client_key)
}

/// Resolves when a task allowed to run for `max_run_ms` runs out of it;
/// never, for an unlimited one. A Tasks front-end races its work against
/// this, so a task still running then is stopped and failed then, not
/// whenever someone next happens to ask the store about it.
pub async fn ttl_elapsed(max_run_ms: Option<i64>) {
    match max_run_ms.and_then(|ms| u64::try_from(ms).ok()) {
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => std::future::pending().await,
    }
}

/// A task's work, ready to run in the background with unified cancellation,
/// a time limit, panic catching, completion recording and status
/// notification.
///
/// Both `2025-11-25` core Tasks and `2026-07-28` `turbomcp-ext-tasks` run
/// detached tool calls through this so time limits, panic handling,
/// `tracing` span parenting, and terminal notifications stay identical across
/// protocol revisions.
#[must_use = "a task's work runs only once it is spawned"]
pub struct TaskWork {
    store: Arc<dyn TaskBackend>,
    task_id: String,
    cancel: CancellationToken,
    max_run_ms: Option<i64>,
    grace: Option<Duration>,
}

impl core::fmt::Debug for TaskWork {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TaskWork")
            .field("task_id", &self.task_id)
            .field("max_run_ms", &self.max_run_ms)
            .field("grace", &self.grace)
            .finish_non_exhaustive()
    }
}

impl TaskWork {
    /// The work of `task_id`, which `store` holds and `cancel` stops (the
    /// token the task was created with). No time limit until
    /// [`with_max_run_ms`](Self::with_max_run_ms) sets one, and the server's
    /// default cancellation grace (30 s) until
    /// [`with_cancellation_grace`](Self::with_cancellation_grace) sets
    /// another.
    pub fn new(
        store: Arc<dyn TaskBackend>,
        task_id: impl Into<String>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            store,
            task_id: task_id.into(),
            cancel,
            max_run_ms: None,
            grace: Some(crate::config::DEFAULT_CANCELLATION_GRACE),
        }
    }

    /// Stop the work and fail the task once it has run `max_run_ms` (`None`
    /// for no limit).
    pub fn with_max_run_ms(mut self, max_run_ms: Option<i64>) -> Self {
        self.max_run_ms = max_run_ms;
        self
    }

    /// How long the work has to stop its own way once the task is cancelled
    /// (`None`: as long as it takes), as a call's handler has (see
    /// [`ServerConfig::with_cancellation_grace`](crate::ServerConfig::with_cancellation_grace)).
    /// Work still running then is dropped at its next `.await`. A front-end
    /// running a call as a task passes the server's, which
    /// [`CallRunner::cancellation_grace`](crate::CallRunner::cancellation_grace)
    /// carries to an extension.
    pub fn with_cancellation_grace(mut self, grace: Option<Duration>) -> Self {
        self.grace = grace;
        self
    }

    /// Spawn `work`. `map_result` turns how it ended (its output, or the
    /// panic message) into the task's outcome, which is recorded in the
    /// store; `on_terminal` then hears the task's id, to tell its
    /// subscribers. A task cancelled from outside (`tasks/cancel`, the
    /// store's expiry, its session ending) is already terminal: `on_terminal`
    /// hears it at once, and nothing is recorded.
    pub fn spawn<F, M, N, NFut>(
        self,
        work: F,
        map_result: M,
        on_terminal: N,
    ) -> tokio::task::JoinHandle<()>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
        M: FnOnce(Result<F::Output, String>) -> TaskOutcome + Send + 'static,
        N: FnOnce(String) -> NFut + Send + 'static,
        NFut: Future<Output = ()> + Send + 'static,
    {
        let Self {
            store,
            task_id,
            cancel,
            max_run_ms,
            grace,
        } = self;
        let span = tracing::info_span!("turbomcp.task", "turbomcp.task.id" = %task_id);
        let fut = async move {
            store.work_started(&task_id).await;
            {
                let mut work = std::pin::pin!(turbomcp_service::spi::catch_panic(work));
                let outcome = tokio::select! {
                    // `tasks/cancel`, expiry purge in `TaskStore::live()`, or
                    // session teardown already transitioned the record.
                    () = cancel.cancelled() => None,
                    // Out of time: stop the work and fail the task now.
                    () = ttl_elapsed(max_run_ms) => {
                        cancel.cancel();
                        Some(TaskOutcome::expired(max_run_ms.unwrap_or_default()))
                    }
                    // Catch panics so a panicking handler never leaves the
                    // task permanently `working`.
                    out = &mut work => Some(map_result(out)),
                };
                match outcome {
                    Some(outcome) => {
                        store.complete(&task_id, outcome).await;
                        on_terminal(task_id.clone()).await;
                    }
                    // Notify subscribers at once, then give the handler its
                    // grace to stop its own way before dropping it.
                    None => {
                        on_terminal(task_id.clone()).await;
                        match grace {
                            Some(grace) => {
                                let _ = tokio::time::timeout(grace, work).await;
                            }
                            None => {
                                let _ = work.await;
                            }
                        }
                    }
                }
            }
            store.work_ended(&task_id).await;
        };
        tokio::spawn(tracing::Instrument::instrument(fut, span))
    }
}

/// Resolves to the client's answer to one input request (its result, or the
/// JSON-RPC error it answered with), or `None` when the task ends (or is
/// forgotten) first.
pub type InputWaiter = BoxFuture<'static, Option<Result<Value, JsonRpcError>>>;

/// What a task's work reports about itself. Fields left `None` keep their
/// value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TaskUpdate {
    /// A new status message: what the work is doing ("Progress descriptions
    /// for `working`").
    pub status_message: Option<String>,
    /// A new polling interval to suggest, in milliseconds.
    pub poll_interval_ms: Option<i64>,
}

impl TaskUpdate {
    /// Set the status message.
    #[must_use]
    pub fn status_message(message: impl Into<String>) -> Self {
        Self {
            status_message: Some(message.into()),
            ..Self::default()
        }
    }

    /// Suggest a new polling interval, in milliseconds.
    #[must_use]
    pub fn poll_interval_ms(interval_ms: i64) -> Self {
        Self {
            poll_interval_ms: Some(interval_ms),
            ..Self::default()
        }
    }
}

/// Pluggable task storage, fronted by both wires.
///
/// The bundled [`TaskStore`] is the in-memory default; a shared store (a
/// database, a cache) lets tasks outlive a process or be read from any
/// replica. All methods are async so a backend may live out of process.
///
/// Contract notes for implementors:
/// - a task begins `working`, moves between `working` and `input_required`,
///   and reaches a terminal status once; terminal statuses never transition
///   again, and a late [`complete`](Self::complete) is a no-op;
/// - a task still running at its time limit
///   ([`NewTask::max_run_ms`], which is its TTL unless set apart) fails, and
///   a finished one may be deleted a TTL after it finished; the TTL a task
///   reports counts from its creation;
/// - every owner-taking method treats another owner's task as unknown
///   ([`TaskError::NotFound`]);
/// - [`create`](Self::create) returns only once the task is durably stored
///   ("A server MUST NOT return `CreateTaskResult` until the task is durably
///   created");
/// - the `cancel` token handed to `create` stops the task's work, and the
///   work, like the token and every [`InputWaiter`], is process-local. A
///   shared backend reaches work on another replica its own way (pub/sub),
///   or routes each task's requests to the replica running it.
#[async_trait]
pub trait TaskBackend: Send + Sync {
    /// Create a `working` task for `owner`, driven by `cancel`.
    async fn create(
        &self,
        owner: &TaskOwner,
        task: NewTask,
        cancel: CancellationToken,
    ) -> Result<TaskSnapshot, TaskError>;

    /// Record how the task's underlying request ended. A no-op if the task is
    /// already terminal or gone.
    async fn complete(&self, task_id: &str, outcome: TaskOutcome);

    /// The task's work reports on itself. Bumps `lastUpdatedAt` when
    /// something changed, and returns whether it did. A no-op on a terminal
    /// task, whose status message says how it ended.
    async fn update(&self, task_id: &str, update: TaskUpdate) -> Result<bool, TaskError>;

    /// The task's current state.
    async fn get(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError>;

    /// The owner's tasks, oldest first, paginated. The cursor is
    /// backend-defined and opaque to clients.
    async fn list(
        &self,
        owner: &TaskOwner,
        cursor: Option<&str>,
        page_size: usize,
    ) -> Result<(Vec<TaskSnapshot>, Option<String>), TaskError>;

    /// Fire the task's token and mark it `cancelled`.
    /// [`TaskError::AlreadyTerminal`] if it had already finished.
    async fn cancel(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError>;

    /// Wait until the task is terminal, then return its outcome.
    async fn wait_result(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<Result<Value, JsonRpcError>, TaskError>;

    /// The task's work needs input: record `request` as outstanding under a
    /// key derived from `key` and unique over the task's lifetime ("keys MUST
    /// be unique ... and never reused"), mark a `working` task
    /// `input_required`, and return what resolves with the answer.
    async fn request_input(
        &self,
        task_id: &str,
        key: &str,
        request: Value,
    ) -> Result<InputWaiter, TaskError>;

    /// The client's answers to outstanding input requests, by key. Answers
    /// for keys that aren't outstanding are ignored, and a partial set is
    /// accepted; a task left waiting on nothing goes back to `working`.
    /// Returns whether the status changed.
    async fn provide_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        responses: &Map<String, Value>,
    ) -> Result<bool, TaskError>;

    /// The client refused the outstanding input request `key` with `error`
    /// (on `2025-11-25`, where it answers the server's own request): resolve
    /// its waiter with the error, so the work sees it rather than waiting out
    /// the task's TTL, and treat the key as answered. Returns whether the
    /// status changed.
    async fn fail_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        key: &str,
        error: JsonRpcError,
    ) -> Result<bool, TaskError>;

    /// A `2025-11-25` session ended: cancel its running tasks and forget all
    /// of them. The default does nothing, which suits a backend whose tasks
    /// outlive sessions by design.
    async fn end_session(&self, _session_id: &SessionId) {}

    /// The task's work has started ([`TaskWork`] says so first thing). A
    /// backend that limits how many tasks an owner runs counts the task
    /// against that limit until [`work_ended`](Self::work_ended), even once
    /// it is terminal: a handler that goes on after `tasks/cancel`, while it
    /// unwinds, still runs, and a client that cancels a task to start
    /// another mustn't run more at once than the limit. The default does
    /// nothing.
    async fn work_started(&self, _task_id: &str) {}

    /// The task's work has ended: it returned, or it was dropped once it ran
    /// out of time or past its cancellation grace. The default does nothing.
    async fn work_ended(&self, _task_id: &str) {}
}

/// A task's in-execution input state: what its work is waiting on.
#[derive(Default)]
struct Inputs {
    /// Outstanding input requests, keyed by their task-unique key.
    outstanding: Map<String, Value>,
    /// What resolves each outstanding key's waiter.
    waiters: HashMap<String, PendingInput>,
    /// Each issued key and the last suffix issued from it. Repeated keys
    /// resume from that suffix instead of rescanning the full history.
    used: HashMap<String, usize>,
}

struct PendingInput {
    reply: oneshot::Sender<Result<Value, JsonRpcError>>,
    /// Request plus its two map keys. The historical key remains charged
    /// through the end of the task to prevent key reuse.
    bytes: usize,
}

struct Entry {
    /// Monotonic insertion sequence, immune to wall-clock adjustments, used
    /// for stable `tasks/list` keyset pagination.
    seq: u64,
    owner: TaskOwner,
    /// What its running slot counts against, when not its owner.
    quota_key: Option<String>,
    status: TaskStatus,
    status_message: Option<String>,
    created_wall: OffsetDateTime,
    updated_wall: OffsetDateTime,
    created: Instant,
    /// When it reached a terminal status.
    finished: Option<Instant>,
    ttl_ms: Option<i64>,
    max_run_ms: Option<i64>,
    poll_interval_ms: Option<i64>,
    outcome: Option<Arc<Result<Value, JsonRpcError>>>,
    /// Serialized caller payloads retained by this entry, including active
    /// input and status state. Internal fixed-size diagnostics are metadata.
    payload_bytes: usize,
    /// Live status message's share of the charge, for replacement.
    status_bytes: usize,
    cancel: CancellationToken,
    /// Its work has started and not yet ended (see
    /// [`TaskBackend::work_started`]): the task holds its running slot, and
    /// stays, however it finished.
    work_running: bool,
    /// Its session ended while its work ran: kept only to hold its slot,
    /// and gone when the work ends.
    forgotten: bool,
    /// Wakes `wait_result` on every transition; dropped with the entry.
    notify: watch::Sender<()>,
    inputs: Inputs,
}

impl Entry {
    fn ttl(&self) -> Option<Duration> {
        self.ttl_ms
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
    }

    /// When a running task runs out its time (`None` if unlimited or beyond
    /// representable `Instant`).
    fn deadline(&self) -> Option<Instant> {
        self.max_run_ms
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
            .and_then(|limit| self.created.checked_add(limit))
    }

    /// The TTL to report, which the spec counts from creation. A task that
    /// must finish within its TTL reports it as it is. One that may run
    /// longer is kept for its TTL once it finishes, so it reports the time
    /// it has run (or ran) plus that, a value that grows while it runs ("This
    /// value MAY change over the lifetime of a task").
    fn reported_ttl_ms(&self) -> Option<i64> {
        let ttl = self.ttl_ms?;
        if self.max_run_ms == self.ttl_ms {
            return Some(ttl);
        }
        let ran = self
            .finished
            .unwrap_or_else(Instant::now)
            .duration_since(self.created);
        Some(ttl.saturating_add(i64::try_from(ran.as_millis()).unwrap_or(i64::MAX)))
    }

    /// Counts against its owner's running limit: not yet finished, or its
    /// work still unwinding after it was.
    fn holds_slot(&self) -> bool {
        !self.status.is_terminal() || self.work_running
    }

    /// When it finished, if it did and its work is over, so only a stored
    /// result is left of it.
    fn settled_at(&self) -> Option<Instant> {
        self.finished.filter(|_| !self.work_running)
    }

    /// Finished, and kept for a full TTL since.
    fn collectable(&self, now: Instant) -> bool {
        match (self.settled_at(), self.ttl()) {
            (Some(finished), Some(ttl)) => now.duration_since(finished) > ttl,
            _ => false,
        }
    }

    fn touch(&mut self) {
        self.updated_wall = OffsetDateTime::now_utc();
        let _ = self.notify.send(());
    }

    /// An `input_required` task with nothing left outstanding goes back to
    /// `working`. Returns whether it did.
    fn resume_if_answered(&mut self) -> bool {
        if self.status == TaskStatus::InputRequired && self.inputs.outstanding.is_empty() {
            self.status = TaskStatus::Working;
            self.touch();
            return true;
        }
        false
    }

    fn finish(
        &mut self,
        status: TaskStatus,
        message: Option<String>,
        outcome: Result<Value, JsonRpcError>,
        payload_bytes: usize,
    ) {
        self.status = status;
        self.status_message = message;
        self.outcome = Some(Arc::new(outcome));
        self.payload_bytes = payload_bytes;
        self.finished = Some(Instant::now());
        self.status_bytes = 0;
        self.inputs = Inputs::default();
        self.touch();
    }

    fn snapshot(&self, id: &str) -> TaskSnapshot {
        TaskSnapshot {
            task_id: id.to_owned(),
            status: self.status,
            status_message: self.status_message.clone(),
            created_at: rfc3339(self.created_wall),
            last_updated_at: rfc3339(self.updated_wall),
            ttl_ms: self.reported_ttl_ms(),
            poll_interval_ms: self.poll_interval_ms,
            input_requests: self.inputs.outstanding.clone(),
            outcome: self.outcome.as_deref().cloned(),
        }
    }

    /// Snapshot without cloning the potentially multi-MiB `outcome` payload,
    /// for `tasks/list` which never emits outcomes on the wire.
    fn snapshot_summary(&self, id: &str) -> TaskSnapshot {
        TaskSnapshot {
            task_id: id.to_owned(),
            status: self.status,
            status_message: self.status_message.clone(),
            created_at: rfc3339(self.created_wall),
            last_updated_at: rfc3339(self.updated_wall),
            ttl_ms: self.reported_ttl_ms(),
            poll_interval_ms: self.poll_interval_ms,
            input_requests: self.inputs.outstanding.clone(),
            outcome: None,
        }
    }
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339)
        .unwrap_or_else(|_| String::from("1970-01-01T00:00:00Z"))
}

type IdGenerator = Arc<dyn Fn() -> String + Send + Sync>;

/// Bounded, in-memory task registry: the default [`TaskBackend`] for both
/// wires.
///
/// # Retention and quotas
///
/// The store charges serialized JSON bytes for caller-provided results,
/// errors (including data), status messages, input requests and each stored
/// copy of an input key. An error's message also counts when copied into the
/// status. Each account (quota key or owner) and the entire store have limits
/// in addition to the per-task cap. These are payload limits. They exclude
/// allocator and index overhead, IDs, owner metadata, fixed-size internal
/// diagnostics for expiry, cancellation and quota failures, and copies
/// already returned to readers or sent to work.
///
/// Replacing status releases the previous charge. Answering or refusing input
/// releases its request and pending keys. One copy of every issued key stays
/// charged to prevent reuse until the task ends. Updates and input requests
/// that would exceed a limit return [`TaskError::CapacityExhausted`] without
/// changing the task. Finishing replaces all live state with the outcome.
/// Removal releases the remaining charge.
///
/// A running handler keeps its slot through cancellation cleanup. Once work
/// stops, a terminal task counts against the settled task limit. Only that
/// account's oldest settled tasks can be evicted for capacity or byte pressure.
/// Expiry is processed on access. Input waiters resolve to `None` when the
/// task ends. A result waiter that observes eviction before reading the
/// outcome gets [`TaskError::NotFound`], just like a subsequent lookup.
pub struct TaskStore {
    inner: Mutex<Store>,
    next_seq: AtomicU64,
    /// Per-store HMAC-SHA256 key signing opaque `tasks/list` pagination
    /// cursors so forged, tampered, or cross-store cursors are rejected.
    cursor_key: zeroize::Zeroizing<[u8; 32]>,
    capacity: usize,
    owner_limit: usize,
    poll_interval_ms: Option<i64>,
    max_result_bytes: usize,
    max_total_bytes: usize,
    /// Finished tasks one owner keeps; `None`: an eighth of the capacity.
    owner_retention: Option<usize>,
    /// Result bytes one owner keeps; `None`: an eighth of the total.
    owner_max_bytes: Option<usize>,
    ids: IdGenerator,
}

impl core::fmt::Debug for TaskStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TaskStore")
            .field("capacity", &self.capacity)
            .field("owner_limit", &self.owner_limit)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .field("max_result_bytes", &self.max_result_bytes)
            .field("max_total_bytes", &self.max_total_bytes)
            .field("owner_retention", &self.owner_retention())
            .field("owner_max_bytes", &self.owner_max_bytes())
            .field("live", &self.inner.lock().len())
            .finish_non_exhaustive()
    }
}

impl Default for TaskStore {
    fn default() -> Self {
        let mut key = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *key).expect("the OS random source is unavailable");
        Self {
            inner: Mutex::new(Store::default()),
            next_seq: AtomicU64::new(1),
            cursor_key: key,
            capacity: Self::DEFAULT_CAPACITY,
            owner_limit: Self::DEFAULT_OWNER_LIMIT,
            poll_interval_ms: Some(Self::DEFAULT_POLL_INTERVAL_MS),
            max_result_bytes: Self::DEFAULT_MAX_RESULT_BYTES,
            max_total_bytes: Self::DEFAULT_MAX_TOTAL_BYTES,
            owner_retention: None,
            owner_max_bytes: None,
            ids: Arc::new(|| uuid::Uuid::new_v4().to_string()),
        }
    }
}

impl TaskStore {
    /// How many tasks the store holds, across every owner, by default.
    pub const DEFAULT_CAPACITY: usize = 1024;
    /// How many tasks one owner may have running at once, by default.
    pub const DEFAULT_OWNER_LIMIT: usize = 64;
    /// The polling interval suggested when the front-end names none, in
    /// milliseconds.
    pub const DEFAULT_POLL_INTERVAL_MS: i64 = 500;
    /// The largest serialized payload a task keeps, by
    /// default: 16 MiB.
    pub const DEFAULT_MAX_RESULT_BYTES: usize = 16 * 1024 * 1024;
    /// Total serialized payload bytes kept across all stored tasks, by default:
    /// 256 MiB.
    pub const DEFAULT_MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;

    /// Cap the serialized [payload](TaskStore#retention-and-quotas) of each
    /// task at `bytes`. An oversized outcome fails the task.
    #[must_use]
    pub fn with_max_result_bytes(mut self, bytes: usize) -> Self {
        self.max_result_bytes = bytes;
        self
    }

    /// Cap the cumulative serialized payload bytes retained across all
    /// tasks in this store (default: [`Self::DEFAULT_MAX_TOTAL_BYTES`]). When a
    /// newly completed task would push the store over this budget, its
    /// owner's oldest finished tasks make room; if they can't, the task fails
    /// with an error saying so rather than drop another owner's result.
    #[must_use]
    pub fn with_max_total_bytes(mut self, bytes: usize) -> Self {
        self.max_total_bytes = bytes;
        self
    }

    /// Hold at most `capacity` tasks. When full, the oldest finished task of
    /// the owner starting a new one makes room; one with none finished is
    /// refused, and so another owner's result is kept until its TTL lapses.
    #[must_use]
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// Keep at most `tasks` settled tasks per account (default one eighth
    /// of the [capacity](Self::with_capacity), minimum one). Enforced on
    /// settlement, and when starting a task to make room for its result.
    #[must_use]
    pub fn with_owner_retention(mut self, tasks: usize) -> Self {
        self.owner_retention = Some(tasks.max(1));
        self
    }

    /// Cap one account's serialized payload across running and settled tasks
    /// (default one eighth of [`with_max_total_bytes`](Self::with_max_total_bytes)).
    /// A completion can evict that account's oldest settled tasks to make
    /// room. If the outcome still cannot fit, the task fails.
    #[must_use]
    pub fn with_owner_max_bytes(mut self, bytes: usize) -> Self {
        self.owner_max_bytes = Some(bytes);
        self
    }

    fn owner_retention(&self) -> usize {
        self.owner_retention.unwrap_or(self.capacity / 8).max(1)
    }

    fn owner_max_bytes(&self) -> usize {
        self.owner_max_bytes.unwrap_or(self.max_total_bytes / 8)
    }

    /// Let one owner have at most `limit` tasks running at once ("Enforce
    /// limits on concurrent tasks per requestor"). A cancelled task whose
    /// handler is still unwinding counts until it stops (see
    /// [`TaskBackend::work_started`]).
    #[must_use]
    pub fn with_owner_limit(mut self, limit: usize) -> Self {
        self.owner_limit = limit.max(1);
        self
    }

    /// The polling interval to suggest when the front-end names none
    /// (`None`, or one that isn't positive: suggest nothing).
    #[must_use]
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: Option<i64>) -> Self {
        self.poll_interval_ms = poll_interval_ms;
        self
    }

    /// Mint task ids with `ids` instead of random UUIDs: to encode the
    /// replica in each id, say, so a load balancer can route a task's
    /// requests to the replica running it. Each id must be new; a duplicate
    /// fails the create. Each must also be unguessable: the spec requires
    /// ids with enough entropy that no third party can enumerate or guess
    /// them (`2025-11-25` where tasks aren't bound to a caller, and SEP-2663
    /// always), and a task whose owner is [`TaskOwner::Anonymous`] is shared
    /// by every caller without an identity, so its id is all that keeps one
    /// such caller from another's task. Keep a random part (a UUID v4, say)
    /// beside whatever the id encodes; never number tasks in sequence.
    #[must_use]
    pub fn with_id_generator<F>(mut self, ids: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.ids = Arc::new(ids);
        self
    }

    fn payload_limit(&self) -> usize {
        self.max_result_bytes
            .min(self.owner_max_bytes())
            .min(self.max_total_bytes)
    }

    /// Active tasks never evict a completed result to make room for progress
    /// or input. Replacing a message releases its earlier charge atomically.
    fn check_active_payload(
        &self,
        store: &Store,
        entry: &Entry,
        bytes: usize,
    ) -> Result<(), TaskError> {
        let account = &store.accounts[&entry.account()];
        if bytes > self.payload_limit()
            || bytes
                > self
                    .owner_max_bytes()
                    .saturating_sub(account.payload_bytes - entry.payload_bytes)
            || bytes
                > self
                    .max_total_bytes
                    .saturating_sub(store.total_payload_bytes - entry.payload_bytes)
        {
            return Err(TaskError::CapacityExhausted);
        }
        Ok(())
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Store> {
        self.inner.lock()
    }

    /// The store, with every task that ran out its time failed and every
    /// finished one past retention gone. Maintenance follows the deadline
    /// indexes, so a read doesn't scan every task in the registry.
    fn live(&self) -> parking_lot::MutexGuard<'_, Store> {
        let mut map = self.lock();
        map.maintain(Instant::now(), self.owner_retention());
        map
    }

    fn sign_cursor(&self, seq: u64, id: &str) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use hmac::{Hmac, KeyInit as _, Mac as _};
        let payload = format!("{seq}:{id}");
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(&*self.cursor_key).expect("32-byte HMAC key");
        mac.update(payload.as_bytes());
        let tag = mac.finalize().into_bytes();
        let mut raw = Vec::with_capacity(16 + payload.len());
        raw.extend_from_slice(&tag[..16]);
        raw.extend_from_slice(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(raw)
    }

    fn verify_cursor(&self, cursor: &str) -> Result<(u64, String), TaskError> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use hmac::{Hmac, KeyInit as _, Mac as _};
        let raw = URL_SAFE_NO_PAD
            .decode(cursor)
            .map_err(|_| TaskError::InvalidCursor)?;
        if raw.len() <= 16 {
            return Err(TaskError::InvalidCursor);
        }
        let (tag, payload) = raw.split_at(16);
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(&*self.cursor_key).expect("32-byte HMAC key");
        mac.update(payload);
        mac.verify_truncated_left(tag)
            .map_err(|_| TaskError::InvalidCursor)?;
        let text = core::str::from_utf8(payload).map_err(|_| TaskError::InvalidCursor)?;
        let (seq_str, id) = text.split_once(':').ok_or(TaskError::InvalidCursor)?;
        let seq = seq_str
            .parse::<u64>()
            .map_err(|_| TaskError::InvalidCursor)?;
        if seq >= self.next_seq.load(Ordering::Relaxed) {
            return Err(TaskError::InvalidCursor);
        }
        Ok((seq, id.to_owned()))
    }
}

/// Measure `value`'s serialized JSON byte length without allocating, returning
/// `None` as soon as `limit` is exceeded.
fn serialized_size_capped(value: &(impl serde::Serialize + ?Sized), limit: usize) -> Option<usize> {
    struct CountingSink {
        written: usize,
        limit: usize,
    }
    impl std::io::Write for CountingSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written = self.written.saturating_add(buf.len());
            if self.written > self.limit {
                return Err(std::io::Error::other("limit exceeded"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sink = CountingSink { written: 0, limit };
    serde_json::to_writer(&mut sink, value)
        .ok()
        .map(|()| sink.written)
}

/// Whose limits a task counts against: its quota key when it has one (an
/// anonymous caller's address), else its owner.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AccountKey {
    Key(String),
    Owner(TaskOwner),
}

impl AccountKey {
    fn of(quota_key: Option<&str>, owner: &TaskOwner) -> Self {
        quota_key.map_or_else(
            || Self::Owner(owner.clone()),
            |key| Self::Key(key.to_owned()),
        )
    }
}

impl Entry {
    fn account(&self) -> AccountKey {
        AccountKey::of(self.quota_key.as_deref(), &self.owner)
    }
}

#[derive(Default)]
struct AccountIndex {
    tasks: usize,
    running: usize,
    // Break clock ties by creation sequence, independently of random IDs.
    settled: BTreeSet<(Instant, u64, String)>,
    payload_bytes: usize,
}

#[derive(Clone)]
struct IndexState {
    account: AccountKey,
    owner: TaskOwner,
    seq: u64,
    forgotten: bool,
    holds_slot: bool,
    settled_at: Option<Instant>,
    payload_bytes: usize,
    deadline: Option<Instant>,
    expires_at: Option<Instant>,
}

impl IndexState {
    fn of(entry: &Entry) -> Self {
        let deadline = if entry.status.is_terminal() {
            None
        } else {
            entry.deadline()
        };
        let expires_at = entry.settled_at().and_then(|settled| {
            entry
                .ttl()
                .and_then(|ttl| settled.checked_add(ttl))
                // `collectable` is strictly past the TTL.
                .and_then(|at| at.checked_add(Duration::from_nanos(1)))
        });
        Self {
            account: entry.account(),
            owner: entry.owner.clone(),
            seq: entry.seq,
            forgotten: entry.forgotten,
            holds_slot: entry.holds_slot(),
            settled_at: entry.settled_at(),
            payload_bytes: entry.payload_bytes,
            deadline,
            expires_at,
        }
    }
}

/// The registry and the indexes that keep lifecycle maintenance, owner
/// pagination, and quota accounting off a full-map scan.
#[derive(Default)]
struct Store {
    entries: HashMap<String, Entry>,
    accounts: HashMap<AccountKey, AccountIndex>,
    owners: HashMap<TaskOwner, BTreeSet<(u64, String)>>,
    deadlines: BTreeSet<(Instant, String)>,
    expirations: BTreeSet<(Instant, String)>,
    total_payload_bytes: usize,
}

impl Store {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.get(id)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.get_mut(id)
    }

    fn insert(&mut self, id: String, entry: Entry) {
        debug_assert!(!self.entries.contains_key(&id));
        let state = IndexState::of(&entry);
        self.entries.insert(id.clone(), entry);
        self.apply_index(&id, None, Some(state));
    }

    fn remove(&mut self, id: &str) -> Option<Entry> {
        let entry = self.entries.remove(id)?;
        let state = IndexState::of(&entry);
        self.apply_index(id, Some(state), None);
        Some(entry)
    }

    fn update_entry<R>(&mut self, id: &str, update: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let old = IndexState::of(self.entries.get(id)?);
        let result = update(self.entries.get_mut(id)?);
        let new = IndexState::of(self.entries.get(id)?);
        self.apply_index(id, Some(old), Some(new));
        Some(result)
    }

    fn apply_index(&mut self, id: &str, old: Option<IndexState>, new: Option<IndexState>) {
        if let Some(old) = old {
            if let Some(account) = self.accounts.get_mut(&old.account) {
                account.tasks = account.tasks.saturating_sub(1);
                if old.holds_slot {
                    account.running = account.running.saturating_sub(1);
                }
                if let Some(at) = old.settled_at {
                    account.settled.remove(&(at, old.seq, id.to_owned()));
                }
                account.payload_bytes = account.payload_bytes.saturating_sub(old.payload_bytes);
            }
            if self
                .accounts
                .get(&old.account)
                .is_some_and(|account| account.tasks == 0)
            {
                self.accounts.remove(&old.account);
            }
            if !old.forgotten {
                let mut empty = false;
                if let Some(owner) = self.owners.get_mut(&old.owner) {
                    owner.remove(&(old.seq, id.to_owned()));
                    empty = owner.is_empty();
                }
                if empty {
                    self.owners.remove(&old.owner);
                }
            }
            if let Some(deadline) = old.deadline {
                self.deadlines.remove(&(deadline, id.to_owned()));
            }
            if let Some(expires_at) = old.expires_at {
                self.expirations.remove(&(expires_at, id.to_owned()));
            }
            self.total_payload_bytes = self.total_payload_bytes.saturating_sub(old.payload_bytes);
        }
        if let Some(new) = new {
            let account = self.accounts.entry(new.account).or_default();
            account.tasks += 1;
            if new.holds_slot {
                account.running += 1;
            }
            if let Some(at) = new.settled_at {
                account.settled.insert((at, new.seq, id.to_owned()));
            }
            account.payload_bytes = account.payload_bytes.saturating_add(new.payload_bytes);
            if !new.forgotten {
                self.owners
                    .entry(new.owner)
                    .or_default()
                    .insert((new.seq, id.to_owned()));
            }
            if let Some(deadline) = new.deadline {
                self.deadlines.insert((deadline, id.to_owned()));
            }
            if let Some(expires_at) = new.expires_at {
                self.expirations.insert((expires_at, id.to_owned()));
            }
            self.total_payload_bytes = self.total_payload_bytes.saturating_add(new.payload_bytes);
        }
    }

    /// Enforce the count when the task settles, including after work
    /// unwinds. Only settled tasks are eligible for eviction.
    fn trim_settled(&mut self, id: &str, retention: usize) {
        let Some(entry) = self.get(id).filter(|entry| entry.settled_at().is_some()) else {
            return;
        };
        let account = entry.account();
        while self
            .accounts
            .get(&account)
            .is_some_and(|a| a.settled.len() > retention)
        {
            let Some((oldest, _)) = oldest_settled(self, &account, None) else {
                break;
            };
            self.remove(&oldest);
        }
    }

    /// Fail overdue work and collect finished tasks whose retention passed.
    fn maintain(&mut self, now: Instant, retention: usize) {
        while let Some(&(deadline, ref id)) = self.deadlines.iter().next() {
            if deadline > now {
                break;
            }
            let id = id.clone();
            let Some(entry) = self.entries.get(&id) else {
                self.deadlines.remove(&(deadline, id));
                continue;
            };
            if entry.status.is_terminal() || entry.deadline() != Some(deadline) {
                self.deadlines.remove(&(deadline, id));
                continue;
            }
            let error = expired_error(entry.max_run_ms.unwrap_or_default());
            let message = error.message.clone();
            self.update_entry(&id, |entry| {
                entry.cancel.cancel();
                entry.finish(TaskStatus::Failed, Some(message), Err(error), 0);
            });
            self.trim_settled(&id, retention);
        }
        let mut deferred = Vec::new();
        while let Some(&(expires_at, ref id)) = self.expirations.iter().next() {
            if expires_at > now {
                break;
            }
            let id = id.clone();
            if self
                .entries
                .get(&id)
                .is_some_and(|entry| entry.collectable(now))
            {
                self.remove(&id);
                continue;
            }
            // Normally the +1 ns in `IndexState` makes a due entry
            // collectable. A coarse platform clock can land on the same
            // instant instead; defer it rather than dropping the index or
            // spinning here.
            self.expirations.remove(&(expires_at, id.clone()));
            let retry = now.checked_add(Duration::from_nanos(1)).unwrap_or(now);
            deferred.push((retry, id));
        }
        for (at, id) in deferred {
            self.expirations.insert((at, id));
        }
    }
}

/// `account`'s oldest settled task, other than `except`, and its result's
/// size.
fn oldest_settled(
    store: &Store,
    account: &AccountKey,
    except: Option<&str>,
) -> Option<(String, usize)> {
    store
        .accounts
        .get(account)?
        .settled
        .iter()
        .filter(|(_, _, id)| Some(id.as_str()) != except)
        .find_map(|(_, _, id)| {
            store
                .entries
                .get(id)
                .map(|entry| (id.clone(), entry.payload_bytes))
        })
}

/// `id`'s entry, if `owner` holds it.
fn owned<'a>(
    store: &'a mut Store,
    owner: &TaskOwner,
    id: &str,
) -> Result<&'a mut Entry, TaskError> {
    match store.get_mut(id) {
        Some(entry) if &entry.owner == owner && !entry.forgotten => Ok(entry),
        _ => Err(TaskError::NotFound),
    }
}

#[async_trait]
impl TaskBackend for TaskStore {
    async fn create(
        &self,
        owner: &TaskOwner,
        task: NewTask,
        cancel: CancellationToken,
    ) -> Result<TaskSnapshot, TaskError> {
        let mut store = self.live();
        let account = AccountKey::of(task.quota_key.as_deref(), owner);
        let (running, mut settled) = store
            .accounts
            .get(&account)
            .map_or((0, 0), |account| (account.running, account.settled.len()));
        if running >= self.owner_limit {
            return Err(TaskError::OwnerLimitReached);
        }
        // The account's oldest finished tasks make room, for its retention
        // budget and in a full store. Running tasks, and other accounts'
        // results, are never evicted.
        while settled >= self.owner_retention() || store.len() >= self.capacity {
            let Some((id, _)) = oldest_settled(&store, &account, None) else {
                break;
            };
            store.remove(&id);
            settled -= 1;
        }
        if store.len() >= self.capacity {
            return Err(TaskError::CapacityExhausted);
        }
        let id = (self.ids)();
        if store.get(&id).is_some() {
            return Err(TaskError::Unavailable(
                "the task id generator returned an id already in use".to_owned(),
            ));
        }
        let now_wall = OffsetDateTime::now_utc();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let entry = Entry {
            seq,
            owner: owner.clone(),
            quota_key: task.quota_key,
            status: TaskStatus::Working,
            status_message: None,
            created_wall: now_wall,
            updated_wall: now_wall,
            created: Instant::now(),
            finished: None,
            ttl_ms: task.ttl_ms,
            max_run_ms: task.max_run_ms,
            // An interval that isn't positive suggests nothing a client can use.
            poll_interval_ms: task
                .poll_interval_ms
                .filter(|ms| *ms > 0)
                .or(self.poll_interval_ms.filter(|ms| *ms > 0)),
            outcome: None,
            payload_bytes: 0,
            status_bytes: 0,
            cancel,
            notify: watch::channel(()).0,
            inputs: Inputs::default(),
            work_running: false,
            forgotten: false,
        };
        let snapshot = entry.snapshot(&id);
        store.insert(id, entry);
        Ok(snapshot)
    }

    async fn complete(&self, task_id: &str, outcome: TaskOutcome) {
        // Measure serialized result size *before* acquiring the global mutex
        // using a zero-allocation counting sink that aborts immediately past
        // the effective limit.
        let single_cap = self.payload_limit();
        // A failed task can retain both an outcome and a status copy.
        let measured = match &outcome {
            TaskOutcome::Completed(v) => serialized_size_capped(v, single_cap),
            TaskOutcome::FailedResult { result, message } => {
                serialized_size_capped(result, single_cap).and_then(|size| match message {
                    Some(message) => {
                        serialized_size_capped(message, single_cap - size).map(|n| n + size)
                    }
                    None => Some(size),
                })
            }
            TaskOutcome::Error(error) => {
                serialized_size_capped(error, single_cap).and_then(|size| {
                    serialized_size_capped(&error.message, single_cap - size).map(|n| n + size)
                })
            }
        };
        let (outcome, payload_bytes) = match measured {
            Some(bytes) => (outcome, bytes),
            None => (
                TaskOutcome::Error(JsonRpcError {
                    code: turbomcp_core::codes::INTERNAL_ERROR,
                    message: format!(
                        "the task's result exceeds the {} bytes a task may keep",
                        single_cap
                    ),
                    data: None,
                }),
                0,
            ),
        };
        let (status, message, outcome) = match outcome {
            TaskOutcome::Completed(v) => (TaskStatus::Completed, None, Ok(v)),
            TaskOutcome::FailedResult { result, message } => {
                (TaskStatus::Failed, message, Ok(result))
            }
            TaskOutcome::Error(e) => (TaskStatus::Failed, Some(e.message.clone()), Err(e)),
        };
        let mut store = self.live();
        if store
            .get(task_id)
            .is_none_or(|e| e.forgotten || e.status.is_terminal())
        {
            return;
        }
        // The account's oldest finished tasks make room, for its share of
        // the bytes and then for the store's; another account's results are
        // never evicted, so a result there is no room for fails its task.
        let entry = &store.entries[task_id];
        let account = entry.account();
        // Finishing discards the entire active payload, including used keys.
        let mut total = store.total_payload_bytes - entry.payload_bytes;
        let mut own = store.accounts[&account].payload_bytes - entry.payload_bytes;
        while payload_bytes > self.owner_max_bytes().saturating_sub(own)
            || payload_bytes > self.max_total_bytes.saturating_sub(total)
        {
            let Some((id, freed)) = oldest_settled(&store, &account, Some(task_id)) else {
                break;
            };
            store.remove(&id);
            own = own.saturating_sub(freed);
            total = total.saturating_sub(freed);
        }
        let (status, message, outcome, payload_bytes) = if payload_bytes
            > self.max_total_bytes.saturating_sub(total)
            || payload_bytes > self.owner_max_bytes().saturating_sub(own)
        {
            let error = JsonRpcError {
                code: turbomcp_core::codes::INTERNAL_ERROR,
                message: "the task store has no room left for the task's result".to_owned(),
                data: None,
            };
            (
                TaskStatus::Failed,
                Some(error.message.clone()),
                Err(error),
                0,
            )
        } else {
            (status, message, outcome, payload_bytes)
        };
        store.update_entry(task_id, |entry| {
            entry.finish(status, message, outcome, payload_bytes);
        });
        store.trim_settled(task_id, self.owner_retention());
    }

    async fn update(&self, task_id: &str, update: TaskUpdate) -> Result<bool, TaskError> {
        let measured = update
            .status_message
            .as_ref()
            .and_then(|message| serialized_size_capped(message, self.payload_limit()));
        let mut store = self.live();
        let entry = store
            .get(task_id)
            .filter(|e| !e.forgotten)
            .ok_or(TaskError::NotFound)?;
        if entry.status.is_terminal() {
            return Ok(false);
        }
        let message = update
            .status_message
            .filter(|m| entry.status_message.as_ref() != Some(m));
        let interval = update
            .poll_interval_ms
            .filter(|n| entry.poll_interval_ms != Some(*n));
        if message.is_none() && interval.is_none() {
            return Ok(false);
        }
        let status_bytes = if message.is_some() {
            measured.ok_or(TaskError::CapacityExhausted)?
        } else {
            entry.status_bytes
        };
        let bytes = (entry.payload_bytes - entry.status_bytes)
            .checked_add(status_bytes)
            .ok_or(TaskError::CapacityExhausted)?;
        self.check_active_payload(&store, entry, bytes)?;
        store.update_entry(task_id, |entry| {
            if let Some(message) = message {
                entry.status_message = Some(message);
                entry.status_bytes = status_bytes;
                entry.payload_bytes = bytes;
            }
            if let Some(interval) = interval {
                entry.poll_interval_ms = Some(interval);
            }
            entry.touch();
        });
        Ok(true)
    }

    async fn get(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError> {
        // Keep metadata and outcome from the same instant, but copy a
        // potentially multi-MiB result outside the shared store lock.
        let (mut snapshot, outcome) = {
            let mut store = self.live();
            let entry = owned(&mut store, owner, task_id)?;
            (entry.snapshot_summary(task_id), entry.outcome.clone())
        };
        snapshot.outcome = outcome.map(Arc::unwrap_or_clone);
        Ok(snapshot)
    }

    async fn list(
        &self,
        owner: &TaskOwner,
        cursor: Option<&str>,
        page_size: usize,
    ) -> Result<(Vec<TaskSnapshot>, Option<String>), TaskError> {
        // A signed keyset cursor containing `{seq}:{id}` of the last task
        // returned: immune to wall-clock adjustments and timestamp ties, and
        // stable when an earlier task is collected between pages ("tasks/list
        // MUST include every retrievable task"). One this store didn't issue
        // is refused ("Invalid or nonexistent cursor: -32602"): another
        // store's, or a position past every task it has handed out.
        let after = match cursor {
            None => None,
            Some(c) => Some(self.verify_cursor(c)?),
        };
        let store = self.live();
        let take = page_size.saturating_add(1);
        let mut keys: Vec<(u64, String)> = match store.owners.get(owner) {
            Some(indexed) => match &after {
                Some(after) => indexed
                    .range((
                        std::ops::Bound::Excluded(after.clone()),
                        std::ops::Bound::Unbounded,
                    ))
                    .take(take)
                    .cloned()
                    .collect(),
                None => indexed.iter().take(take).cloned().collect(),
            },
            None => Vec::new(),
        };
        let more = keys.len() > page_size;
        keys.truncate(page_size);
        let next = if more {
            keys.last().map(|(seq, id)| self.sign_cursor(*seq, id))
        } else {
            None
        };
        let page = keys
            .iter()
            .filter_map(|(_, id)| store.get(id).map(|entry| entry.snapshot_summary(id)))
            .collect();
        Ok((page, next))
    }

    async fn cancel(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError> {
        let mut store = self.live();
        let entry = owned(&mut store, owner, task_id)?;
        if entry.status.is_terminal() {
            return Err(TaskError::AlreadyTerminal);
        }
        entry.cancel.cancel();
        // The underlying request never finished; its "result" is the
        // cancellation error. The code is implementation-defined: MCP's
        // error-code allocation policy reserves `-32000..-32019` for
        // implementations.
        let error = JsonRpcError {
            code: turbomcp_core::codes::TASK_CANCELLED,
            message: "task cancelled".to_owned(),
            data: None,
        };
        store.update_entry(task_id, |entry| {
            entry.finish(
                TaskStatus::Cancelled,
                Some("the task was cancelled by request".to_owned()),
                Err(error),
                0,
            );
        });
        let snapshot = store.entries[task_id].snapshot(task_id);
        store.trim_settled(task_id, self.owner_retention());
        Ok(snapshot)
    }

    async fn wait_result(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<Result<Value, JsonRpcError>, TaskError> {
        loop {
            let (mut changed, deadline) = {
                let mut store = self.live();
                let entry = owned(&mut store, owner, task_id)?;
                if entry.status.is_terminal() {
                    let outcome = entry.outcome.clone();
                    drop(store);
                    return Ok(outcome.map(Arc::unwrap_or_clone).unwrap_or_else(|| {
                        Err(JsonRpcError {
                            code: turbomcp_core::codes::INTERNAL_ERROR,
                            message: "task finished without an outcome".to_owned(),
                            data: None,
                        })
                    }));
                }
                (entry.notify.subscribe(), entry.deadline())
            }; // the lock is released before waiting
            let woke = match deadline {
                // Nothing touches the store when a task runs out its time,
                // so wake then and look again: that fails it.
                Some(deadline) => {
                    let deadline = tokio::time::Instant::from_std(deadline);
                    tokio::time::timeout_at(deadline, changed.changed())
                        .await
                        .unwrap_or(Ok(()))
                }
                None => changed.changed().await,
            };
            if woke.is_err() {
                // The entry, and its sender, are gone.
                return Err(TaskError::NotFound);
            }
        }
    }

    async fn request_input(
        &self,
        task_id: &str,
        key: &str,
        request: Value,
    ) -> Result<InputWaiter, TaskError> {
        let limit = self.payload_limit();
        let size = serialized_size_capped(&request, limit);
        let mut store = self.live();
        let entry = store
            .get(task_id)
            .filter(|e| !e.forgotten)
            .ok_or(TaskError::NotFound)?;
        if entry.status.is_terminal() {
            return Err(TaskError::AlreadyTerminal);
        }
        // The work's key as it is when fresh, else `key#2`, `key#3`, ...
        let size = size
            .filter(|n| key.len() <= limit - n)
            .ok_or(TaskError::CapacityExhausted)?;
        let mut n = entry.inputs.used.get(key).copied().unwrap_or(0) + 1;
        let mut unique = if n == 1 {
            key.to_owned()
        } else {
            format!("{key}#{n}")
        };
        while entry.inputs.used.contains_key(&unique) {
            n += 1;
            unique = format!("{key}#{n}");
        }
        let key_bytes =
            serialized_size_capped(&unique, limit - size).ok_or(TaskError::CapacityExhausted)?;
        let pending = size
            .checked_add(key_bytes)
            .and_then(|n| n.checked_add(key_bytes))
            .ok_or(TaskError::CapacityExhausted)?;
        let bytes = entry
            .payload_bytes
            .checked_add(pending)
            .and_then(|n| n.checked_add(key_bytes))
            .ok_or(TaskError::CapacityExhausted)?;
        self.check_active_payload(&store, entry, bytes)?;
        let (tx, rx) = oneshot::channel();
        store.update_entry(task_id, |entry| {
            entry.payload_bytes = bytes;
            if let Some(last) = entry.inputs.used.get_mut(key) {
                *last = n;
            }
            entry.inputs.used.insert(unique.clone(), 1);
            entry.inputs.outstanding.insert(unique.clone(), request);
            entry.inputs.waiters.insert(
                unique,
                PendingInput {
                    reply: tx,
                    bytes: pending,
                },
            );
            entry.status = TaskStatus::InputRequired;
            entry.touch();
        });
        Ok(rx.map(Result::ok).boxed())
    }

    async fn provide_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        responses: &Map<String, Value>,
    ) -> Result<bool, TaskError> {
        let mut store = self.live();
        owned(&mut store, owner, task_id)?;
        store
            .update_entry(task_id, |entry| {
                for (key, value) in responses {
                    if let Some(waiter) = entry.inputs.waiters.remove(key) {
                        entry.inputs.outstanding.remove(key);
                        entry.payload_bytes -= waiter.bytes;
                        // A closed receiver means the work already unwound.
                        let _ = waiter.reply.send(Ok(value.clone()));
                    }
                }
                entry.resume_if_answered()
            })
            .ok_or(TaskError::NotFound)
    }

    async fn fail_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        key: &str,
        error: JsonRpcError,
    ) -> Result<bool, TaskError> {
        let mut store = self.live();
        owned(&mut store, owner, task_id)?;
        store
            .update_entry(task_id, |entry| {
                if let Some(waiter) = entry.inputs.waiters.remove(key) {
                    entry.inputs.outstanding.remove(key);
                    entry.payload_bytes -= waiter.bytes;
                    let _ = waiter.reply.send(Err(error));
                }
                entry.resume_if_answered()
            })
            .ok_or(TaskError::NotFound)
    }

    async fn end_session(&self, session_id: &SessionId) {
        let mut store = self.lock();
        let owner = TaskOwner::Session(session_id.as_str().to_owned());
        let ids: Vec<String> = store
            .owners
            .get(&owner)
            .map(|indexed| indexed.iter().map(|(_, id)| id.clone()).collect())
            .unwrap_or_default();
        for id in ids {
            let work_running = store.update_entry(&id, |entry| {
                if !entry.status.is_terminal() {
                    entry.cancel.cancel();
                }
                entry.forgotten = true;
                entry.inputs = Inputs::default();
                entry.outcome = None;
                entry.status_message = None;
                entry.payload_bytes = 0;
                entry.status_bytes = 0;
                entry.touch();
                entry.work_running
            });
            // Work still unwinding keeps only its running slot until it
            // stops; everything else is gone now.
            if work_running == Some(false) {
                store.remove(&id);
            }
        }
    }

    async fn work_started(&self, task_id: &str) {
        self.lock()
            .update_entry(task_id, |entry| entry.work_running = true);
    }

    async fn work_ended(&self, task_id: &str) {
        let mut store = self.lock();
        let forgotten = store.update_entry(task_id, |entry| {
            entry.work_running = false;
            entry.forgotten
        });
        if forgotten == Some(true) {
            store.remove(task_id);
        } else {
            store.trim_settled(task_id, self.owner_retention());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(id: &str) -> TaskOwner {
        TaskOwner::Session(id.to_owned())
    }

    fn sess() -> TaskOwner {
        session("sess")
    }

    async fn create(s: &TaskStore, owner: &TaskOwner, ttl_ms: Option<i64>) -> TaskSnapshot {
        s.create(owner, NewTask::new(ttl_ms), CancellationToken::new())
            .await
            .unwrap()
    }

    /// Check every derived index against the entries, so a lifecycle change
    /// cannot quietly leave quota, pagination, expiry, or byte accounting
    /// answering from stale state.
    fn assert_indexes_match_entries(s: &TaskStore) {
        let store = s.inner.lock();
        let mut accounts: HashMap<AccountKey, AccountIndex> = HashMap::new();
        let mut owners: HashMap<TaskOwner, BTreeSet<(u64, String)>> = HashMap::new();
        let mut deadlines = BTreeSet::new();
        let mut expirations = BTreeSet::new();
        let mut total_payload_bytes = 0usize;

        for (id, entry) in &store.entries {
            let state = IndexState::of(entry);
            assert!(state.payload_bytes <= s.payload_limit());
            let account = accounts.entry(state.account).or_default();
            account.tasks += 1;
            account.running += usize::from(state.holds_slot);
            if let Some(at) = state.settled_at {
                account.settled.insert((at, state.seq, id.clone()));
            }
            account.payload_bytes += state.payload_bytes;
            if !state.forgotten {
                owners
                    .entry(state.owner)
                    .or_default()
                    .insert((state.seq, id.clone()));
            }
            if let Some(at) = state.deadline {
                deadlines.insert((at, id.clone()));
            }
            if let Some(at) = state.expires_at {
                expirations.insert((at, id.clone()));
            }
            total_payload_bytes += state.payload_bytes;
        }

        assert_eq!(store.accounts.len(), accounts.len());
        for (key, expected) in accounts {
            let actual = store.accounts.get(&key).expect("account index");
            assert_eq!(actual.tasks, expected.tasks);
            assert_eq!(actual.running, expected.running);
            assert_eq!(actual.settled, expected.settled);
            assert_eq!(actual.payload_bytes, expected.payload_bytes);
            assert!(actual.payload_bytes <= s.owner_max_bytes());
            assert!(actual.settled.len() <= s.owner_retention());
        }
        assert_eq!(store.owners, owners);
        assert_eq!(store.deadlines, deadlines);
        assert_eq!(store.expirations, expirations);
        assert_eq!(store.total_payload_bytes, total_payload_bytes);
        assert!(total_payload_bytes <= s.max_total_bytes);
    }

    /// Spawn work for `task_id` that has started when this returns, ignores
    /// its token, and ends when the returned sender fires.
    async fn stubborn_work(
        s: &Arc<TaskStore>,
        task_id: &str,
        cancel: CancellationToken,
    ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (started_tx, started) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        let store: Arc<dyn TaskBackend> = s.clone();
        let work = TaskWork::new(store, task_id, cancel).spawn(
            async move {
                let _ = started_tx.send(());
                let _ = released.await;
            },
            |_| TaskOutcome::Completed(json!({})),
            |_| async {},
        );
        started.await.unwrap();
        (release, work)
    }

    /// A handler going on after `tasks/cancel` still runs, so its task keeps
    /// its owner's running slot until it stops: cancelling a task to start
    /// another can't run more at once than the limit.
    #[tokio::test]
    async fn a_cancelled_task_holds_its_slot_while_its_work_unwinds() {
        let s = Arc::new(TaskStore::default().with_owner_limit(1));
        let cancel = CancellationToken::new();
        let task = s
            .create(&sess(), NewTask::new(None), cancel.clone())
            .await
            .unwrap();
        let (release, work) = stubborn_work(&s, &task.task_id, cancel).await;
        s.cancel(&sess(), &task.task_id).await.unwrap();
        assert!(matches!(
            s.create(&sess(), NewTask::new(None), CancellationToken::new())
                .await,
            Err(TaskError::OwnerLimitReached)
        ));
        release.send(()).unwrap();
        work.await.unwrap();
        create(&s, &sess(), None).await;
    }

    /// A session that ends while a task's work unwinds leaves nothing anyone
    /// can read, but the task keeps its slot under its caller's quota key
    /// until the work stops, and is gone then.
    #[tokio::test]
    async fn an_ended_sessions_unwinding_task_holds_its_quota_slot() {
        let s = Arc::new(TaskStore::default().with_owner_limit(1));
        let at = || NewTask::new(None).with_quota_key(Some("192.0.2.1".to_owned()));
        let cancel = CancellationToken::new();
        let task = s.create(&session("a"), at(), cancel.clone()).await.unwrap();
        let (release, work) = stubborn_work(&s, &task.task_id, cancel).await;
        s.end_session(&"a".into()).await;
        assert!(matches!(
            s.get(&session("a"), &task.task_id).await,
            Err(TaskError::NotFound)
        ));
        assert!(s.list(&session("a"), None, 10).await.unwrap().0.is_empty());
        assert!(matches!(
            s.create(&session("b"), at(), CancellationToken::new())
                .await,
            Err(TaskError::OwnerLimitReached)
        ));
        release.send(()).unwrap();
        work.await.unwrap();
        s.create(&session("b"), at(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(s.lock().len(), 1);
        assert_indexes_match_entries(&s);
    }

    /// Lifecycle operations update all derived indexes together: owner
    /// pagination, quota/running counts, retention, byte budgets, expiry and
    /// the hidden remainder of an ended session.
    #[tokio::test]
    async fn lifecycle_operations_keep_every_index_consistent() {
        let s = Arc::new(
            TaskStore::default()
                .with_capacity(256)
                .with_owner_limit(64)
                .with_owner_retention(4)
                .with_max_total_bytes(4096)
                .with_owner_max_bytes(1024),
        );
        let owner = session("indexed");
        let quota = || NewTask::new(Some(5_000)).with_quota_key(Some("192.0.2.9".into()));
        let mut ids = Vec::new();
        for _ in 0..12 {
            let task = s
                .create(&owner, quota(), CancellationToken::new())
                .await
                .unwrap();
            ids.push(task.task_id);
        }
        for id in &ids[..6] {
            s.work_started(id).await;
        }
        for id in ids.iter().step_by(2) {
            s.complete(
                id,
                TaskOutcome::Completed(json!({"payload": "x".repeat(32)})),
            )
            .await;
        }
        for id in ids[1..6].iter().step_by(2) {
            s.cancel(&owner, id).await.unwrap();
        }
        for id in &ids[..6] {
            s.work_ended(id).await;
        }
        assert_indexes_match_entries(&s);

        // The owner's retention budget and result-byte budget both evict
        // through the settled index.
        for _ in 0..12 {
            let task = s
                .create(&owner, quota(), CancellationToken::new())
                .await
                .unwrap();
            s.complete(&task.task_id, TaskOutcome::Completed(json!("y".repeat(64))))
                .await;
        }
        assert_indexes_match_entries(&s);

        let (page, cursor) = s.list(&owner, None, 3).await.unwrap();
        assert_eq!(page.len(), 3);
        assert!(cursor.is_some());
        let (next, _) = s.list(&owner, cursor.as_deref(), 3).await.unwrap();
        assert_eq!(next.len(), 3);
        assert!(
            page.iter()
                .all(|task| next.iter().all(|n| n.task_id != task.task_id))
        );
        assert_indexes_match_entries(&s);

        s.end_session(&SessionId::from("indexed")).await;
        assert!(s.list(&owner, None, 10).await.unwrap().0.is_empty());
        assert_indexes_match_entries(&s);
    }

    #[tokio::test]
    async fn active_payload_charges_are_atomic_and_released_on_each_transition() {
        let s = TaskStore::default()
            .with_max_total_bytes(64)
            .with_owner_max_bytes(48);
        let a = session("a");
        let b = session("b");
        let kept = create(&s, &b, None).await.task_id;
        let result = json!("x".repeat(30));
        s.complete(&kept, TaskOutcome::Completed(result.clone()))
            .await;
        let id = create(&s, &a, None).await.task_id;
        let bytes = || s.lock().total_payload_bytes;
        s.update(&id, TaskUpdate::status_message("starting"))
            .await
            .unwrap();
        assert_eq!(bytes(), 42);
        s.update(&id, TaskUpdate::status_message("ok"))
            .await
            .unwrap();
        assert_eq!(bytes(), 36);
        let answer = s.request_input(&id, "a", json!(true)).await.unwrap();
        assert_eq!(bytes(), 49); // true and three copies of "a"
        assert_eq!(
            s.update(&id, TaskUpdate::status_message("x".repeat(20)))
                .await,
            Err(TaskError::CapacityExhausted)
        );
        assert!(matches!(
            s.request_input(&id, "b", json!("x".repeat(8))).await,
            Err(TaskError::CapacityExhausted)
        ));
        assert_eq!(bytes(), 49);
        let got = s.get(&a, &id).await.unwrap();
        assert_eq!(got.status_message.as_deref(), Some("ok"));
        assert_eq!(got.input_requests.len(), 1);
        s.provide_input(&a, &id, json!({"a": 1}).as_object().unwrap())
            .await
            .unwrap();
        assert_eq!(answer.await, Some(Ok(json!(1))));
        assert_eq!(bytes(), 39); // one historical key
        let refused = s.request_input(&id, "b", json!(null)).await.unwrap();
        let error = expired_error(1);
        s.fail_input(&a, &id, "b", error.clone()).await.unwrap();
        assert_eq!(refused.await, Some(Err(error)));
        assert_eq!(bytes(), 42);
        let pending = s.request_input(&id, "c", json!(0)).await.unwrap();
        s.cancel(&a, &id).await.unwrap();
        assert_eq!(pending.await, None);
        assert_eq!(bytes(), 32);
        assert_eq!(s.wait_result(&b, &kept).await.unwrap(), Ok(result));
        assert_indexes_match_entries(&s);
    }

    #[tokio::test]
    async fn errors_and_failed_tool_statuses_share_the_outcome_budget() {
        let s = TaskStore::default().with_owner_max_bytes(100);
        let id = create(&s, &sess(), None).await.task_id;
        let error = JsonRpcError {
            code: turbomcp_core::codes::INTERNAL_ERROR,
            message: "oops".into(),
            data: Some(json!({"x": 7})),
        };
        let expected = serde_json::to_vec(&error).unwrap().len()
            + serde_json::to_vec(&error.message).unwrap().len();
        s.complete(&id, TaskOutcome::Error(error)).await;
        assert_eq!(s.lock().total_payload_bytes, expected);
        for outcome in [
            TaskOutcome::Error(JsonRpcError {
                code: turbomcp_core::codes::INTERNAL_ERROR,
                message: "oops".into(),
                data: Some(json!("x".repeat(100))),
            }),
            TaskOutcome::failed_result(json!(null), Some("x".repeat(100))),
        ] {
            let task = create(&s, &sess(), None).await;
            s.complete(&task.task_id, outcome).await;
            let error = s
                .wait_result(&sess(), &task.task_id)
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.message.contains("100 bytes"));
            assert!(error.data.is_none());
            assert_eq!(s.lock().total_payload_bytes, expected);
        }
        let active = create(&s, &sess(), None).await.task_id;
        assert_eq!(
            s.update(&active, TaskUpdate::status_message("m".repeat(80)))
                .await,
            Err(TaskError::CapacityExhausted)
        );
        s.end_session(&"sess".into()).await;
        assert_eq!(s.lock().total_payload_bytes, 0);
        assert_indexes_match_entries(&s);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_settlement_trims_only_the_finishing_account() {
        let s = Arc::new(
            TaskStore::default()
                .with_owner_retention(1)
                .with_owner_max_bytes(128)
                .with_max_total_bytes(160),
        );
        let owners = [session("a"), TaskOwner::Principal("b".into())];
        let barrier = Arc::new(tokio::sync::Barrier::new(9));
        let mut workers = Vec::new();
        for owner in owners.iter().cycle().take(8) {
            let id = create(&s, owner, None).await.task_id;
            s.work_started(&id).await;
            let (s, barrier) = (s.clone(), barrier.clone());
            workers.push(tokio::spawn(async move {
                barrier.wait().await;
                s.complete(&id, TaskOutcome::Completed(json!("payload")))
                    .await;
                s.work_ended(&id).await;
            }));
        }
        barrier.wait().await;
        for worker in workers {
            worker.await.unwrap();
        }
        assert_eq!(s.lock().total_payload_bytes, 18);
        for owner in owners {
            let (tasks, _) = s.list(&owner, None, 10).await.unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                s.wait_result(&owner, &tasks[0].task_id).await.unwrap(),
                Ok(json!("payload"))
            );
        }
        assert_indexes_match_entries(&s);
    }

    #[tokio::test]
    async fn eviction_and_session_teardown_wake_existing_waiters() {
        let s = TaskStore::default().with_owner_retention(1);
        let owner = sess();
        let first = create(&s, &owner, None).await.task_id;
        let second = create(&s, &owner, None).await.task_id;
        let mut waiter = s.wait_result(&owner, &first);
        assert!(futures::poll!(&mut waiter).is_pending());
        s.complete(&first, TaskOutcome::Completed(json!(1))).await;
        s.complete(&second, TaskOutcome::Completed(json!(2))).await;
        assert_eq!(waiter.await, Err(TaskError::NotFound));
        let id = create(&s, &owner, None).await.task_id;
        s.work_started(&id).await;
        let input = s.request_input(&id, "a", json!(null)).await.unwrap();
        let mut waiter = s.wait_result(&owner, &id);
        assert!(futures::poll!(&mut waiter).is_pending());
        s.end_session(&"sess".into()).await;
        assert_eq!(input.await, None);
        assert_eq!(waiter.await, Err(TaskError::NotFound));
        assert_eq!(s.lock().total_payload_bytes, 0);
        s.work_ended(&id).await;
        assert_indexes_match_entries(&s);
    }

    #[tokio::test]
    async fn expiry_releases_input_and_trims_settled_tasks() {
        let s = TaskStore::default().with_owner_retention(1);
        let other = create(&s, &session("other"), None).await.task_id;
        s.complete(&other, TaskOutcome::Completed(json!(true)))
            .await;
        let old = create(&s, &sess(), None).await.task_id;
        let id = create(&s, &sess(), Some(60_000)).await.task_id;
        s.complete(&old, TaskOutcome::Completed(json!("old"))).await;
        let input = s.request_input(&id, "a", json!(null)).await.unwrap();
        s.lock()
            .maintain(Instant::now() + Duration::from_secs(61), 1);
        assert_eq!(input.await, None);
        assert_eq!(s.get(&sess(), &old).await, Err(TaskError::NotFound));
        assert_eq!(s.lock().total_payload_bytes, 4);
        assert_eq!(
            s.wait_result(&session("other"), &other).await.unwrap(),
            Ok(json!(true))
        );
        assert_indexes_match_entries(&s);
    }

    /// A result over the byte bound fails its task with an error saying so,
    /// instead of being kept for `tasks/result`.
    #[tokio::test]
    async fn an_oversized_result_fails_the_task() {
        let s = TaskStore::default().with_max_result_bytes(16);
        let task = create(&s, &sess(), None).await;
        s.complete(
            &task.task_id,
            TaskOutcome::Completed(json!({ "text": "far more than sixteen bytes" })),
        )
        .await;
        let got = s.get(&sess(), &task.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Failed);
        assert!(matches!(got.outcome, Some(Err(e)) if e.message.contains("16 bytes")));
    }

    /// Pages pick up after the last task returned, so one collected between
    /// pages doesn't push another off the end of the earlier page unseen.
    #[tokio::test]
    async fn list_pages_survive_a_task_leaving_between_them() {
        let s = TaskStore::default();
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(create(&s, &sess(), None).await.task_id);
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let (first, cursor) = s.list(&sess(), None, 2).await.unwrap();
        assert_eq!(first.len(), 2);
        // The first task leaves (cancelled, then collected by capacity).
        s.lock().remove(&ids[0]);
        let (second, cursor) = s.list(&sess(), cursor.as_deref(), 2).await.unwrap();
        assert_eq!(
            second.iter().map(|t| t.task_id.clone()).collect::<Vec<_>>(),
            ids[2..].to_vec()
        );
        assert!(cursor.is_none());
        assert_eq!(
            s.list(&sess(), Some("garbage"), 2).await.unwrap_err(),
            TaskError::InvalidCursor
        );
    }

    /// Anonymous callers share an owner, but each client address has its own
    /// running limit: one can't spend the slots of the others.
    #[tokio::test]
    async fn the_running_limit_counts_against_the_quota_key() {
        let s = TaskStore::default().with_owner_limit(1);
        let anon = TaskOwner::Anonymous;
        let at = |addr: &str| NewTask::new(None).with_quota_key(Some(addr.to_owned()));
        s.create(&anon, at("10.0.0.1"), CancellationToken::new())
            .await
            .expect("first from one address");
        assert_eq!(
            s.create(&anon, at("10.0.0.1"), CancellationToken::new())
                .await
                .unwrap_err(),
            TaskError::OwnerLimitReached
        );
        s.create(&anon, at("10.0.0.2"), CancellationToken::new())
            .await
            .expect("another address has slots of its own");
    }

    #[tokio::test]
    async fn lifecycle_working_to_completed() {
        let s = TaskStore::default();
        let snap = create(&s, &sess(), Some(60_000)).await;
        assert_eq!(snap.status, TaskStatus::Working);
        assert_eq!(snap.ttl_ms, Some(60_000));
        assert_eq!(
            snap.poll_interval_ms,
            Some(TaskStore::DEFAULT_POLL_INTERVAL_MS)
        );
        // RFC 3339 timestamps render.
        assert!(snap.created_at.contains('T'));

        s.complete(&snap.task_id, TaskOutcome::Completed(json!({"done": true})))
            .await;
        let got = s.get(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Completed);
        assert_eq!(got.outcome.unwrap().unwrap()["done"], true);

        let outcome = s.wait_result(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(outcome.unwrap()["done"], true);
    }

    #[tokio::test]
    async fn wait_result_blocks_until_terminal() {
        let s = Arc::new(TaskStore::default());
        let snap = create(&s, &sess(), None).await;
        let waiter = {
            let s = Arc::clone(&s);
            let id = snap.task_id.clone();
            tokio::spawn(async move { s.wait_result(&sess(), &id).await })
        };
        tokio::task::yield_now().await;
        s.complete(&snap.task_id, TaskOutcome::Completed(json!("late")))
            .await;
        let outcome = waiter.await.unwrap().unwrap();
        assert_eq!(outcome.unwrap(), json!("late"));
    }

    /// Nothing touches the store when a task runs out its TTL, so a blocked
    /// `wait_result` has to wake for it on its own.
    #[tokio::test]
    async fn wait_result_wakes_when_the_ttl_fails_the_task() {
        let s = TaskStore::default();
        let snap = create(&s, &sess(), Some(30)).await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            s.wait_result(&sess(), &snap.task_id),
        )
        .await
        .expect("woke at the deadline")
        .unwrap();
        assert!(outcome.unwrap_err().message.contains("time limit"));
    }

    #[tokio::test]
    async fn cancel_fires_token_and_rejects_terminal() {
        let s = TaskStore::default();
        let token = CancellationToken::new();
        let snap = s
            .create(&sess(), NewTask::new(Some(1000)), token.clone())
            .await
            .unwrap();

        let cancelled = s.cancel(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert!(token.is_cancelled());

        // Terminal cancel → AlreadyTerminal; completion after cancel is a no-op.
        assert_eq!(
            s.cancel(&sess(), &snap.task_id).await,
            Err(TaskError::AlreadyTerminal)
        );
        s.complete(&snap.task_id, TaskOutcome::Completed(json!("too late")))
            .await;
        assert_eq!(
            s.get(&sess(), &snap.task_id).await.unwrap().status,
            TaskStatus::Cancelled
        );

        let outcome = s.wait_result(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(
            outcome.unwrap_err().code,
            turbomcp_core::codes::TASK_CANCELLED
        );
    }

    #[tokio::test]
    async fn another_owner_sees_nothing() {
        let s = TaskStore::default();
        let snap = create(&s, &session("alice"), None).await;
        for other in [
            session("mallory"),
            TaskOwner::Principal("alice".into()),
            TaskOwner::Anonymous,
        ] {
            assert_eq!(s.get(&other, &snap.task_id).await, Err(TaskError::NotFound));
            assert_eq!(
                s.cancel(&other, &snap.task_id).await,
                Err(TaskError::NotFound)
            );
            assert_eq!(
                s.provide_input(&other, &snap.task_id, &Map::new()).await,
                Err(TaskError::NotFound)
            );
            assert!(s.list(&other, None, 10).await.unwrap().0.is_empty());
        }
        assert_eq!(
            s.list(&session("alice"), None, 10).await.unwrap().0.len(),
            1
        );
    }

    #[tokio::test]
    async fn list_paginates_with_offset_cursor() {
        let s = TaskStore::default();
        for _ in 0..5 {
            create(&s, &sess(), None).await;
        }
        let (first, next) = s.list(&sess(), None, 2).await.unwrap();
        assert_eq!(first.len(), 2);
        let (second, next2) = s.list(&sess(), next.as_deref(), 2).await.unwrap();
        assert_eq!(second.len(), 2);
        let (third, end) = s.list(&sess(), next2.as_deref(), 2).await.unwrap();
        assert_eq!(third.len(), 1);
        assert!(end.is_none());
        assert_eq!(
            s.list(&sess(), Some("bogus"), 2).await,
            Err(TaskError::InvalidCursor)
        );
    }

    /// "Invalid or nonexistent cursor in `tasks/list`: `-32602`": a cursor
    /// this store never issued is refused, not read as a place in the list.
    /// One from another store (a server since restarted, another replica),
    /// one in beta.2's shape, and one naming a position past every task
    /// handed out each read as an empty or partial last page, so a client
    /// stopped short where an error would have told it to start over.
    #[tokio::test]
    async fn a_cursor_this_store_never_issued_is_refused() {
        async fn issued_by(s: &TaskStore) -> String {
            for _ in 0..3 {
                create(s, &sess(), None).await;
            }
            s.list(&sess(), None, 1).await.unwrap().1.expect("a cursor")
        }
        let ours = TaskStore::default();
        let cursor = issued_by(&ours).await;
        assert!(ours.list(&sess(), Some(&cursor), 1).await.is_ok());

        let restarted = TaskStore::default();
        issued_by(&restarted).await;
        assert_eq!(
            restarted.list(&sess(), Some(&cursor), 1).await,
            Err(TaskError::InvalidCursor),
            "another store's cursor"
        );
        let first_id = ours.list(&sess(), None, 1).await.unwrap().0[0]
            .task_id
            .clone();
        for stale in [format!("1:{first_id}"), format!("999:{first_id}")] {
            assert_eq!(
                ours.list(&sess(), Some(&stale), 1).await,
                Err(TaskError::InvalidCursor),
                "{stale}"
            );
        }
        // Tampering with any character of the HMAC-signed cursor is refused.
        let mut tampered = cursor.into_bytes();
        let last = tampered.len() - 1;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered).unwrap();
        assert_eq!(
            ours.list(&sess(), Some(&tampered), 1).await,
            Err(TaskError::InvalidCursor),
            "a tampered cursor"
        );
    }

    /// "When the tool result has `isError` set to `true`, the task should reach
    /// `failed` status", and `tasks/result` still returns that result.
    #[tokio::test]
    async fn a_failed_result_is_a_failed_task_that_still_returns_its_result() {
        let s = TaskStore::default();
        let snap = create(&s, &sess(), None).await;
        s.complete(
            &snap.task_id,
            TaskOutcome::failed_result(
                json!({ "isError": true }),
                Some("the tool reported an error".into()),
            ),
        )
        .await;
        let got = s.get(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Failed);
        assert_eq!(
            got.status_message.as_deref(),
            Some("the tool reported an error")
        );
        let outcome = s.wait_result(&sess(), &snap.task_id).await.unwrap();
        assert_eq!(got.outcome, Some(outcome.clone()));
        assert_eq!(outcome.unwrap()["isError"], true);
    }

    #[tokio::test]
    async fn an_error_outcome_carries_its_message() {
        let s = TaskStore::default();
        let snap = create(&s, &TaskOwner::Anonymous, None).await;
        let error = JsonRpcError {
            code: turbomcp_core::codes::INTERNAL_ERROR,
            message: "boom".into(),
            data: None,
        };
        s.complete(&snap.task_id, TaskOutcome::Error(error.clone()))
            .await;
        let got = s.get(&TaskOwner::Anonymous, &snap.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Failed);
        assert_eq!(got.status_message.as_deref(), Some("boom"));
        assert_eq!(got.outcome, Some(Err(error)));
    }

    /// One owner cannot hold more than its share, and a full store makes room
    /// by dropping finished tasks, never running ones.
    #[tokio::test]
    async fn limits_are_per_owner_and_capacity_evicts_finished_tasks() {
        let s = TaskStore::default().with_capacity(3).with_owner_limit(2);
        let a1 = create(&s, &session("a"), None).await;
        create(&s, &session("a"), None).await;
        assert_eq!(
            s.create(&session("a"), NewTask::new(None), CancellationToken::new())
                .await,
            Err(TaskError::OwnerLimitReached)
        );
        // Another owner is unaffected.
        create(&s, &TaskOwner::Principal("b".into()), None).await;
        // Full, and nothing is finished.
        assert_eq!(
            s.create(&session("c"), NewTask::new(None), CancellationToken::new())
                .await,
            Err(TaskError::CapacityExhausted)
        );
        // Once one finishes, it makes room for its owner, not another.
        s.complete(&a1.task_id, TaskOutcome::Completed(json!(1)))
            .await;
        assert_eq!(
            s.create(&session("c"), NewTask::new(None), CancellationToken::new())
                .await,
            Err(TaskError::CapacityExhausted)
        );
        create(&s, &session("a"), None).await;
        assert_eq!(
            s.get(&session("a"), &a1.task_id).await,
            Err(TaskError::NotFound)
        );
    }

    /// A result is its owner's until its TTL lapses: one owner finishing
    /// task after task, and never fetching them, makes room among its own
    /// results, not by dropping another owner's.
    #[tokio::test]
    async fn one_owners_results_never_push_out_anothers() {
        let s = TaskStore::default().with_capacity(8).with_owner_limit(2);
        let b = TaskOwner::Principal("b".into());
        let kept = create(&s, &b, None).await;
        s.complete(&kept.task_id, TaskOutcome::Completed(json!("b's")))
            .await;
        for _ in 0..20 {
            let task = create(&s, &session("a"), None).await;
            s.complete(&task.task_id, TaskOutcome::Completed(json!("a's")))
                .await;
        }
        let got = s.get(&b, &kept.task_id).await.unwrap();
        assert_eq!(got.outcome, Some(Ok(json!("b's"))));
    }

    /// The same holds for the bytes the store keeps: one owner's results go
    /// over its share by dropping its own oldest ones.
    #[tokio::test]
    async fn one_owners_bytes_never_push_out_anothers_results() {
        let s = TaskStore::default().with_max_total_bytes(1600);
        let big = || json!("x".repeat(90));
        let b = TaskOwner::Principal("b".into());
        let kept = create(&s, &b, None).await;
        s.complete(&kept.task_id, TaskOutcome::Completed(big()))
            .await;
        let mut last = None;
        for _ in 0..40 {
            let task = create(&s, &session("a"), None).await;
            s.complete(&task.task_id, TaskOutcome::Completed(big()))
                .await;
            last = Some(task.task_id);
        }
        let got = s.get(&b, &kept.task_id).await.unwrap();
        assert_eq!(got.outcome, Some(Ok(big())));
        // The newest of the other owner's results is the one it keeps.
        let newest = s.get(&session("a"), &last.unwrap()).await.unwrap();
        assert_eq!(newest.outcome, Some(Ok(big())));
    }

    /// A result the store has no room for, once its owner's own results
    /// have made what room they can, fails its task rather than drop another
    /// owner's.
    #[tokio::test]
    async fn a_result_with_no_room_left_fails_its_task() {
        let s = TaskStore::default()
            .with_max_total_bytes(200)
            .with_owner_max_bytes(200);
        let big = || json!("x".repeat(90));
        let mut kept = Vec::new();
        for owner in ["b", "c"] {
            let owner = TaskOwner::Principal(owner.into());
            let task = create(&s, &owner, None).await;
            s.complete(&task.task_id, TaskOutcome::Completed(big()))
                .await;
            kept.push((owner, task.task_id));
        }
        let task = create(&s, &session("a"), None).await;
        s.complete(&task.task_id, TaskOutcome::Completed(big()))
            .await;
        let got = s.get(&session("a"), &task.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Failed);
        assert!(matches!(got.outcome, Some(Err(e)) if e.message.contains("no room")));
        for (owner, id) in kept {
            let got = s.get(&owner, &id).await.unwrap();
            assert_eq!(got.outcome, Some(Ok(big())));
        }
    }

    /// A task given a time limit apart from its TTL (none, here) runs past
    /// the TTL; the TTL it reports counts from creation, so it grows while
    /// the task runs, and the task is kept for a full TTL once it finishes.
    #[tokio::test]
    async fn a_task_free_of_a_time_limit_outlives_its_ttl() {
        let s = TaskStore::default();
        let cancel = CancellationToken::new();
        let task = s
            .create(
                &sess(),
                NewTask::new(Some(200)).with_max_run_ms(None),
                cancel.clone(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let running = s.get(&sess(), &task.task_id).await.unwrap();
        assert_eq!(running.status, TaskStatus::Working);
        assert!(!cancel.is_cancelled());
        assert!(
            running.ttl_ms.is_some_and(|ttl| ttl >= 450),
            "counted from creation: {:?}",
            running.ttl_ms
        );

        s.complete(&task.task_id, TaskOutcome::Completed(json!("done")))
            .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let done = s.get(&sess(), &task.task_id).await.unwrap();
        assert_eq!(done.status, TaskStatus::Completed);
        let reported = done.ttl_ms.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            s.get(&sess(), &task.task_id).await.unwrap().ttl_ms,
            Some(reported),
            "fixed once finished"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            s.get(&sess(), &task.task_id).await,
            Err(TaskError::NotFound),
            "collected a TTL after finishing"
        );
    }

    /// "servers MAY mark a task as `failed` at any point after the TTL
    /// elapses, and subsequently delete it". Deleting it outright would leave
    /// the poller with an unknown task and no idea what happened.
    #[tokio::test]
    async fn an_overdue_task_fails_visibly_and_is_deleted_a_ttl_later() {
        let s = TaskStore::default();
        let cancel = CancellationToken::new();
        let short = s
            .create(&sess(), NewTask::new(Some(30)), cancel.clone())
            .await
            .unwrap();
        let unlimited = create(&s, &sess(), None).await;

        tokio::time::sleep(Duration::from_millis(45)).await;
        let overdue = s.get(&sess(), &short.task_id).await.unwrap();
        assert_eq!(overdue.status, TaskStatus::Failed);
        assert!(
            overdue
                .status_message
                .as_deref()
                .is_some_and(|m| m.contains("time limit")),
            "{:?}",
            overdue.status_message
        );
        assert!(cancel.is_cancelled(), "its work is told to stop");

        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(
            s.get(&sess(), &short.task_id).await,
            Err(TaskError::NotFound),
            "collected a TTL after finishing"
        );
        assert!(
            s.get(&sess(), &unlimited.task_id).await.is_ok(),
            "only None is unlimited"
        );
    }

    /// Nothing can ask about a dead session's tasks, so they are cancelled and
    /// released rather than left holding capacity until their TTL.
    #[tokio::test]
    async fn ending_a_session_cancels_and_releases_its_tasks() {
        let s = TaskStore::default();
        let token = CancellationToken::new();
        let snap = s
            .create(&session("gone"), NewTask::new(None), token.clone())
            .await
            .unwrap();
        let kept = create(&s, &session("kept"), None).await;
        let principal = create(&s, &TaskOwner::Principal("gone".into()), None).await;
        s.end_session(&"gone".into()).await;
        assert!(token.is_cancelled());
        assert_eq!(
            s.get(&session("gone"), &snap.task_id).await,
            Err(TaskError::NotFound)
        );
        assert!(s.get(&session("kept"), &kept.task_id).await.is_ok());
        assert!(
            s.get(&TaskOwner::Principal("gone".into()), &principal.task_id)
                .await
                .is_ok(),
            "a principal's tasks don't end with a session of the same name"
        );
    }

    #[tokio::test]
    async fn the_front_end_poll_interval_wins_over_the_store_default() {
        let s = TaskStore::default().with_poll_interval_ms(Some(10));
        let defaulted = create(&s, &sess(), None).await;
        assert_eq!(defaulted.poll_interval_ms, Some(10));
        let named = s
            .create(
                &sess(),
                NewTask::new(None).with_poll_interval_ms(Some(250)),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(named.poll_interval_ms, Some(250));
    }

    #[tokio::test]
    async fn an_interval_that_is_not_positive_suggests_nothing() {
        let s = TaskStore::default();
        let named = |ms| NewTask::new(None).with_poll_interval_ms(Some(ms));
        let zero = s
            .create(&sess(), named(0), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            zero.poll_interval_ms,
            Some(TaskStore::DEFAULT_POLL_INTERVAL_MS)
        );
        let s = TaskStore::default().with_poll_interval_ms(Some(-1));
        let negative = s
            .create(&sess(), named(-5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(negative.poll_interval_ms, None);
    }

    #[tokio::test]
    async fn a_custom_id_generator_names_tasks_and_a_duplicate_fails() {
        let s = TaskStore::default().with_id_generator(|| "replica-a.1".to_owned());
        let first = create(&s, &sess(), None).await;
        assert_eq!(first.task_id, "replica-a.1");
        assert!(matches!(
            s.create(&sess(), NewTask::new(None), CancellationToken::new())
                .await,
            Err(TaskError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn input_flow_request_get_provide_resume() {
        let s = TaskStore::default();
        let owner = TaskOwner::Principal("alice".into());
        let task = create(&s, &owner, None).await;

        // Requesting flips a working task to input_required…
        let waiter = s
            .request_input(
                &task.task_id,
                "confirm",
                json!({"method": "elicitation/create"}),
            )
            .await
            .unwrap();
        let got = s.get(&owner, &task.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::InputRequired);
        // …and the snapshot carries every outstanding request.
        assert!(got.input_requests.contains_key("confirm"));

        // Answers for keys never issued are ignored; still waiting.
        let mut wrong = Map::new();
        wrong.insert("never-issued".into(), json!({}));
        assert_eq!(
            s.provide_input(&owner, &task.task_id, &wrong).await,
            Ok(false)
        );

        // The matching answer resolves the waiter and the task works again.
        let mut responses = Map::new();
        responses.insert("confirm".into(), json!({"action": "accept"}));
        assert_eq!(
            s.provide_input(&owner, &task.task_id, &responses).await,
            Ok(true)
        );
        assert_eq!(waiter.await.unwrap().unwrap()["action"], "accept");
        let got = s.get(&owner, &task.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Working);
        assert!(got.input_requests.is_empty());

        // A second answer for the same key is already satisfied: ignored.
        let mut again = Map::new();
        again.insert("confirm".into(), json!({"action": "decline"}));
        assert_eq!(
            s.provide_input(&owner, &task.task_id, &again).await,
            Ok(false)
        );
    }

    /// A client that refuses an input request (a JSON-RPC error, on
    /// `2025-11-25`) unblocks the work with that error instead of leaving it
    /// waiting until the TTL.
    #[tokio::test]
    async fn a_refused_input_request_resolves_with_the_error() {
        let s = TaskStore::default();
        let owner = sess();
        let task = create(&s, &owner, None).await;
        let waiter = s
            .request_input(
                &task.task_id,
                "confirm",
                json!({"method": "sampling/createMessage"}),
            )
            .await
            .unwrap();
        let refusal = JsonRpcError {
            code: turbomcp_core::codes::METHOD_NOT_FOUND,
            message: "sampling not supported".into(),
            data: None,
        };
        assert_eq!(
            s.fail_input(&owner, &task.task_id, "confirm", refusal.clone())
                .await,
            Ok(true)
        );
        assert_eq!(waiter.await.unwrap(), Err(refusal));
        let got = s.get(&owner, &task.task_id).await.unwrap();
        assert_eq!(got.status, TaskStatus::Working);
    }

    #[tokio::test]
    async fn input_keys_are_unique_over_the_task_lifetime() {
        let s = TaskStore::default();
        let task = create(&s, &sess(), None).await;
        let _first = s
            .request_input(&task.task_id, "confirm", json!({"n": 1}))
            .await
            .unwrap();
        let _second = s
            .request_input(&task.task_id, "confirm", json!({"n": 2}))
            .await
            .unwrap();
        let outstanding = s.get(&sess(), &task.task_id).await.unwrap().input_requests;
        assert_eq!(outstanding.len(), 2);
        assert!(outstanding.contains_key("confirm"));
        assert!(outstanding.contains_key("confirm#2"));
        let _literal = s
            .request_input(&task.task_id, "confirm#3", json!(3))
            .await
            .unwrap();
        let _again = s
            .request_input(&task.task_id, "confirm", json!(4))
            .await
            .unwrap();
        assert_eq!(
            s.get(&sess(), &task.task_id).await.unwrap().input_requests["confirm#4"],
            4
        );
    }

    #[tokio::test]
    async fn cancel_unblocks_an_awaiting_input() {
        let s = TaskStore::default();
        let task = create(&s, &sess(), None).await;
        let waiter = s
            .request_input(&task.task_id, "confirm", json!({}))
            .await
            .unwrap();

        s.cancel(&sess(), &task.task_id).await.unwrap();
        // The waiter resolves empty, so awaiting work unwinds instead of
        // hanging.
        assert_eq!(waiter.await, None);
        // A terminal task takes no new input requests…
        assert!(matches!(
            s.request_input(&task.task_id, "again", json!({})).await,
            Err(TaskError::AlreadyTerminal)
        ));
        // …and no longer shows the old ones.
        assert!(
            s.get(&sess(), &task.task_id)
                .await
                .unwrap()
                .input_requests
                .is_empty()
        );
    }
}
