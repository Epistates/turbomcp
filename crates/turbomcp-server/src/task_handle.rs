//! A handler's way to the task it runs as: [`TaskHandle`] on its context, and
//! the [`TaskLink`] a Tasks front-end binds it to.
//!
//! Whether a call becomes a task is decided after its context is built (on
//! `2026-07-28` the Tasks extension decides once it sees the prepared call),
//! so the handle is late-bound: the dispatcher shares one [`TaskSlot`]
//! between the context and the [`CallRunner`](crate::CallRunner), and the
//! front-end that creates the task fills it before the work starts. A call
//! that never becomes a task keeps an empty slot, and its handle stays inert.
//!
//! A tool declared `#[tool(task, defer_task)]` decides for itself instead: it
//! runs synchronously, gathering input over MRTR rounds, until its handler
//! calls [`TaskHandle::start`], and the dispatcher turns the call into a task
//! at that point (SEP-2663: "resolve all MRTR exchanges synchronously before
//! creating the task").

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;
use turbomcp_core::{CancellationToken, McpError, McpResult};

use crate::tasks::{TaskBackend, TaskUpdate};

/// Called with a task's id whenever its work changed it, so a front-end can
/// tell subscribers.
type ChangeHook = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a task's work reaches its task through: the store, the task's id
/// and cancellation, and who to tell when the work changes it.
#[derive(Clone)]
pub struct TaskLink {
    store: Arc<dyn TaskBackend>,
    task_id: String,
    cancel: CancellationToken,
    on_change: Option<ChangeHook>,
}

impl core::fmt::Debug for TaskLink {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TaskLink")
            .field("task_id", &self.task_id)
            .finish_non_exhaustive()
    }
}

impl TaskLink {
    /// The link to task `task_id` in `store`, whose work stops on `cancel`.
    #[must_use]
    pub fn new(
        store: Arc<dyn TaskBackend>,
        task_id: impl Into<String>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            store,
            task_id: task_id.into(),
            cancel,
            on_change: None,
        }
    }

    /// Run `hook` with the task's id each time the work changes the task
    /// (its status message, its polling interval, a request for input). The
    /// Tasks extension pushes `notifications/tasks` from here.
    #[must_use]
    pub fn on_change<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_change = Some(Arc::new(move |task_id| Box::pin(hook(task_id))));
        self
    }

    /// The task's id.
    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    async fn changed(&self) {
        if let Some(hook) = &self.on_change {
            hook(self.task_id.clone()).await;
        }
    }

    pub(crate) async fn update(&self, update: TaskUpdate) {
        match self.store.update(&self.task_id, update).await {
            Ok(true) => self.changed().await,
            Ok(false) => {}
            Err(e) => tracing::debug!(error = ?e, task = %self.task_id, "task update dropped"),
        }
    }

    /// Ask the client for input through the task: publish the request, so
    /// the task reads `input_required` with it outstanding, and wait for
    /// `tasks/update` to answer it (SEP-2663 §Task Update Requests).
    pub(crate) async fn request_input(&self, key: &str, request: Value) -> McpResult<Value> {
        let answer = self
            .store
            .request_input(&self.task_id, key, request)
            .await
            .map_err(|_| {
                McpError::internal("the task is no longer live; client input is unavailable")
            })?;
        self.changed().await;
        tokio::select! {
            () = self.cancel.cancelled() => Err(McpError::internal(
                "the task was cancelled while awaiting client input",
            )),
            answer = answer => match answer {
                Some(Ok(value)) => Ok(value),
                // Only `2025-11-25` answers with an error (its client replies
                // to the server's own request); `tasks/update` carries results.
                Some(Err(error)) => Err(McpError::from_jsonrpc(
                    &error,
                    &turbomcp_core::ProtocolVersion::V2025_11_25,
                )),
                None => Err(McpError::internal("the task ended before the client answered")),
            },
        }
    }
}

/// The late-bound [`TaskLink`] a call's context shares with its
/// [`CallRunner`](crate::CallRunner); filled once, before the work starts,
/// if the call becomes a task.
pub(crate) type TaskSlot = Arc<OnceLock<TaskLink>>;

/// A deferred call's request to become a task: the dispatcher answers on the
/// enclosed sender once it has decided, whichever way.
pub(crate) type StartRequest = oneshot::Sender<()>;

/// The handler's end of a deferred start: one request, taken by the first
/// [`TaskHandle::start`].
#[derive(Clone, Default)]
pub(crate) struct TaskStarter(Arc<Mutex<Option<oneshot::Sender<StartRequest>>>>);

impl TaskStarter {
    /// A starter, and the receiver the dispatcher watches for its request.
    pub(crate) fn new() -> (Self, oneshot::Receiver<StartRequest>) {
        let (tx, rx) = oneshot::channel();
        (Self(Arc::new(Mutex::new(Some(tx)))), rx)
    }

    fn take(&self) -> Option<oneshot::Sender<StartRequest>> {
        self.0.lock().take()
    }
}

impl core::fmt::Debug for TaskStarter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TaskStarter").finish_non_exhaustive()
    }
}

/// The task a handler runs as, if it runs as one: `ctx.task`.
///
/// Inert outside a task, so a handler can report unconditionally:
///
/// ```
/// # async fn report(ctx: &turbomcp_server::CallToolContext) {
/// ctx.task.set_status_message("indexing shard 3 of 8").await;
/// # }
/// ```
///
/// Inside a task, [`ctx.progress`](crate::ProgressReporter) reports land in
/// the task's status message too, which on `2026-07-28` is the only progress
/// channel a task has ("`notifications/progress` ... are not supported on
/// tasks").
#[derive(Clone, Debug, Default)]
pub struct TaskHandle {
    slot: Option<TaskSlot>,
    /// Set only on a deferred call (`#[tool(task, defer_task)]`) that could
    /// become a task: how [`start`](Self::start) asks.
    starter: Option<TaskStarter>,
}

impl TaskHandle {
    /// A handle for a call that cannot become a task.
    #[must_use]
    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    /// A handle that becomes live once `slot` is filled.
    #[must_use]
    pub(crate) fn bound(slot: TaskSlot) -> Self {
        Self {
            slot: Some(slot),
            starter: None,
        }
    }

    /// A handle for a deferred call: live once `slot` is filled, which
    /// happens when the handler asks through `starter` and a Tasks extension
    /// takes the call.
    #[must_use]
    pub(crate) fn deferred(slot: TaskSlot, starter: TaskStarter) -> Self {
        Self {
            slot: Some(slot),
            starter: Some(starter),
        }
    }

    pub(crate) fn link(&self) -> Option<&TaskLink> {
        self.slot.as_ref().and_then(|slot| slot.get())
    }

    /// Whether this call is running as a task.
    #[must_use]
    pub fn is_task(&self) -> bool {
        self.link().is_some()
    }

    /// The task's id, when this call runs as one.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.link().map(TaskLink::task_id)
    }

    /// Become a task now, and answer whether the call runs as one.
    ///
    /// For a tool declared `#[tool(task, defer_task)]`: the call runs
    /// synchronously until here, so its handler can ask the client for input
    /// over `2026-07-28` MRTR rounds first. Calling `start` returns
    /// `CreateTaskResult` to the client, and the rest of the handler runs as
    /// the task; input it asks for after this goes through the task
    /// (`input_required`, answered by `tasks/update`).
    ///
    /// ```
    /// # use turbomcp_server::CallToolContext;
    /// # async fn book(ctx: &CallToolContext, name: String) {
    /// // …MRTR rounds that gathered `name`…
    /// ctx.task.start().await;
    /// // …long work, now running as a task…
    /// # }
    /// ```
    ///
    /// `false` means the call keeps running synchronously, and that's fine:
    /// the client didn't declare the Tasks extension, or the call came over
    /// a revision without it, or the extension declined. Already a task:
    /// `true` with no effect. Repeat calls return the first one's answer.
    pub async fn start(&self) -> bool {
        if self.is_task() {
            return true;
        }
        let Some(request) = self.starter.as_ref().and_then(TaskStarter::take) else {
            return false;
        };
        let (decided, answer) = oneshot::channel();
        if request.send(decided).is_ok() {
            // Either answer means the dispatcher has decided: the slot is
            // filled now if the call became a task.
            let _ = answer.await;
        }
        self.is_task()
    }

    /// Say what the work is doing, as the task's `statusMessage`. A no-op
    /// outside a task.
    pub async fn set_status_message(&self, message: impl Into<String>) {
        if let Some(link) = self.link() {
            link.update(TaskUpdate::status_message(message)).await;
        }
    }

    /// Suggest how often the client should poll from now on. A no-op outside
    /// a task.
    pub async fn set_poll_interval(&self, interval: Duration) {
        if let Some(link) = self.link() {
            let ms = i64::try_from(interval.as_millis()).unwrap_or(i64::MAX);
            link.update(TaskUpdate::poll_interval_ms(ms)).await;
        }
    }
}
