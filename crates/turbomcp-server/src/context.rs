//! Per-RPC context types.
//!
//! Each handler method receives a *typed* context that wraps the shared
//! [`RequestContext`] and conditionally exposes capabilities only valid for that
//! method. The load-bearing example: `tools/call` may return an
//! `InputRequiredResult` (MRTR), so its context carries a [`ClientHandle`];
//! `tools/list` may not, so its context never will — calling `ctx.client` from
//! a `list_tools` handler is a *type error*, not a runtime check.
//!
//! The MRTR-capable contexts ([`CallToolContext`], [`ReadResourceContext`],
//! [`GetPromptContext`]) are exactly the three RPCs SEP-2322 allows
//! `InputRequiredResult` on; the `*list*` and `complete` contexts stay plain
//! by design. Each is `#[non_exhaustive]`, so promotions are non-breaking.

use crate::logging::LogSender;
use crate::mrtr::ClientHandle;
use crate::progress::ProgressReporter;
use crate::subscriptions::Subscriber;
use crate::task_handle::TaskHandle;
use turbomcp_core::{CancellationToken, RequestContext};

/// Define a per-RPC context that wraps only the shared [`RequestContext`].
macro_rules! plain_context {
    ($(#[$attr:meta])* $name:ident, $what:literal) => {
        #[doc = concat!("Context for `", $what, "`.")]
        ///
        /// Wraps the shared per-request metadata. (Not MRTR-capable, so no
        /// `ClientHandle` — by design, per SEP-2322.)
        $(#[$attr])*
        #[derive(Debug, Clone)]
        #[non_exhaustive]
        pub struct $name {
            /// Shared per-request metadata.
            pub base: RequestContext,
        }

        impl $name {
            /// Wrap a [`RequestContext`].
            #[must_use]
            pub fn new(base: RequestContext) -> Self {
                Self { base }
            }
        }
    };
}

/// Define a per-RPC context for a work-doing method: the plain shape plus the
/// [`ClientHandle`] (MRTR-capable per SEP-2322) and the [`ProgressReporter`].
/// Handlers calling `ctx.client.elicit(…)` are re-executed from the top on
/// each round trip — see [`ClientHandle`].
macro_rules! mrtr_context {
    ($(#[$attr:meta])* $name:ident, $what:literal) => {
        #[doc = concat!("Context for `", $what, "` (MRTR-capable, SEP-2322).")]
        ///
        /// Wraps the shared per-request metadata plus the client-interaction
        /// handle and the request's progress reporter.
        $(#[$attr])*
        #[derive(Debug, Clone)]
        #[non_exhaustive]
        pub struct $name {
            /// Shared per-request metadata.
            pub base: RequestContext,
            /// The handler's channel to the client (elicitation, sampling,
            /// roots). MRTR on the draft; inline bidi on `2025-11-25`.
            pub client: ClientHandle,
            /// Progress reporting for this request; inert unless the request
            /// carried a `_meta.progressToken`.
            pub progress: ProgressReporter,
            /// Structured log messages to the client; inert unless the server
            /// enabled `logging` and the client opted in.
            pub log: LogSender,
            /// The task this call runs as; inert unless it runs as one.
            pub task: TaskHandle,
        }

        impl $name {
            /// Wrap a [`RequestContext`] (with no client channel, progress
            /// token, or log opt-in attached — the dispatcher attaches them
            /// internally).
            #[must_use]
            pub fn new(base: RequestContext) -> Self {
                Self {
                    base,
                    client: ClientHandle::unavailable("no client channel attached"),
                    progress: ProgressReporter::disabled(),
                    log: LogSender::disabled(),
                    task: TaskHandle::disabled(),
                }
            }

            /// Attach the request's client-interaction handle.
            #[must_use]
            pub(crate) fn with_client(mut self, client: ClientHandle) -> Self {
                self.client = client;
                self
            }

            /// Attach the request's progress reporter.
            #[must_use]
            pub(crate) fn with_progress(mut self, progress: ProgressReporter) -> Self {
                self.progress = progress;
                self
            }

            /// Attach the request's log sender.
            #[must_use]
            pub(crate) fn with_log(mut self, log: LogSender) -> Self {
                self.log = log;
                self
            }

            /// Attach the task the call may run as.
            #[must_use]
            #[allow(dead_code)] // only `tools/call` runs as a task, so far
            pub(crate) fn with_task(mut self, task: TaskHandle) -> Self {
                self.task = task;
                self
            }
        }
    };
}

plain_context!(ListToolsContext, "tools/list");
mrtr_context!(CallToolContext, "tools/call");
plain_context!(ListResourcesContext, "resources/list");
plain_context!(ListResourceTemplatesContext, "resources/templates/list");
mrtr_context!(ReadResourceContext, "resources/read");
plain_context!(ListPromptsContext, "prompts/list");
mrtr_context!(GetPromptContext, "prompts/get");
plain_context!(CompleteContext, "completion/complete");
plain_context!(
    /// Seen by [`McpServerCore::on_initialize`](crate::McpServerCore::on_initialize):
    /// `base.client_info` and `base.client_capabilities` are what the client
    /// said in its handshake, `base.protocol_version` the revision
    /// negotiated, and `base.identity` who it authenticated as.
    InitializeContext,
    "initialize"
);
plain_context!(
    /// Seen by [`McpServerCore::on_cancelled`](crate::McpServerCore::on_cancelled):
    /// whose request ended. Request ids are only unique within a session, so
    /// `base.identity` and the session in `base.extensions` are what tell
    /// one caller's cancel from another's.
    CancelledContext,
    "notifications/cancelled"
);

/// Seen by [`WithResources::watch_resource`](crate::WithResources::watch_resource):
/// who started watching a resource, and the request that subscribed
/// (`resources/subscribe`, or the `subscriptions/listen` whose filter names
/// it).
///
/// The watch outlives that request, so `base.cancellation` is a token of
/// its own, which nothing fires: what `base` is for is who asked and how
/// (its `identity`, its `extensions`), as a lookup on the caller's behalf
/// needs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WatchContext {
    /// The subscribing request's metadata.
    pub base: RequestContext,
    /// Who watches: what
    /// [`unwatch_resource`](crate::WithResources::unwatch_resource) names
    /// when the watch ends, and what
    /// [`ServerNotifier::resource_updated_to`](crate::ServerNotifier::resource_updated_to)
    /// picks by.
    pub subscriber: Subscriber,
}

impl WatchContext {
    /// `subscriber`, watching on the strength of the request `base`
    /// describes. `base` gets a cancellation token of its own.
    #[must_use]
    pub fn new(mut base: RequestContext, subscriber: Subscriber) -> Self {
        base.cancellation = CancellationToken::new();
        Self { base, subscriber }
    }

    /// The caller of the request `base` describes, as
    /// [`Subscriber::of`] names it.
    #[must_use]
    pub fn of(base: &RequestContext) -> Self {
        Self::new(base.clone(), Subscriber::of(base))
    }
}
