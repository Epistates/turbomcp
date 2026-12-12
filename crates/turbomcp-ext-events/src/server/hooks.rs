//! The author-facing event-source hooks.

use async_trait::async_trait;
use serde_json::Value;
use turbomcp_core::{McpError, RequestContext, RequestId};

use crate::wire::{Arguments, EventOccurrence, PollResult};

/// One subscription as its source sees it.
#[derive(Clone, Debug)]
pub struct SubscriptionContext {
    /// Event type name.
    pub name: String,
    /// Validated subscription arguments.
    pub arguments: Arguments,
    /// Canonical authenticated principal, when there is one.
    pub principal: Option<String>,
    /// The mode-specific subscription id: the `events/stream` request id,
    /// the webhook subscription id, or `None` for a poll lease.
    pub subscription_id: Option<RequestId>,
    /// The request that established or most recently renewed the
    /// subscription.
    pub request: RequestContext,
}

impl SubscriptionContext {
    /// A principal string safe to use in logs: the subject, never claims.
    #[must_use]
    pub fn log_principal(&self) -> &str {
        self.request
            .identity
            .subject()
            .or(self.principal.as_deref())
            .unwrap_or("anonymous")
    }
}

/// The poll-mode request a source answers.
#[derive(Clone, Debug)]
pub struct PollContext {
    /// Event type name.
    pub name: String,
    /// Validated subscription arguments.
    pub arguments: Arguments,
    /// Resume position supplied by the client.
    pub cursor: Option<String>,
    /// Replay floor relative to now.
    pub max_age_ms: Option<u64>,
    /// Maximum events the source should return.
    pub max_events: Option<std::num::NonZeroUsize>,
    /// The request context (identity, headers, cancellation, …).
    pub request: RequestContext,
}

/// Alias used by [`EventSource::poll`] implementations.
pub type SourceRequest = PollContext;

/// What a source returns for one poll.
#[derive(Clone, Debug)]
pub struct PollBatch {
    /// Events after the supplied cursor.
    pub events: Vec<EventOccurrence>,
    /// Position to persist. `None` means the source has no replay.
    pub cursor: Option<String>,
    /// Events were skipped.
    pub truncated: bool,
    /// More events are available immediately.
    pub has_more: bool,
    /// Recommended delay before the next poll.
    pub next_poll_ms: u64,
}

impl PollBatch {
    /// An empty batch at `cursor`.
    #[must_use]
    pub fn empty(cursor: Option<String>, next_poll_ms: u64) -> Self {
        Self {
            events: Vec::new(),
            cursor,
            truncated: false,
            has_more: false,
            next_poll_ms,
        }
    }

    /// Render the wire result.
    #[must_use]
    pub fn into_result(self, result_type: &str) -> PollResult {
        PollResult {
            result_type: result_type.to_owned(),
            events: self.events,
            cursor: self.cursor,
            truncated: self.truncated,
            has_more: self.has_more,
            next_poll_ms: self.next_poll_ms,
        }
    }
}

/// Per-subscription authorization, lifecycle, and broadcast-shaping hooks.
///
/// All methods default to permissive/no-op behavior. `matches` and
/// `transform` are consulted for direct `emit` fan-out and for the emit-only
/// ring buffer, never for a source's own `poll` result — a poll source owns
/// its argument semantics.
#[async_trait]
pub trait EventHooks: Send + Sync {
    /// Verify the principal may subscribe to this `(name, arguments)`.
    ///
    /// # Errors
    /// Return [`McpError`] with `Forbidden` (`-32024`) to refuse.
    async fn authorize(&self, _subscription: &SubscriptionContext) -> Result<(), McpError> {
        Ok(())
    }

    /// Provision upstream state for a new subscription.
    async fn on_subscribe(&self, _subscription: &SubscriptionContext) {}

    /// Tear down upstream state for an ended subscription.
    async fn on_unsubscribe(&self, _subscription: &SubscriptionContext) {}

    /// Whether a broadcast occurrence matches this subscription.
    async fn matches(&self, _subscription: &SubscriptionContext, _event: &EventOccurrence) -> bool {
        true
    }

    /// Shape a broadcast occurrence for this subscription. `None` drops it.
    ///
    /// # Errors
    /// A transformation failure is reported as a transient delivery error.
    async fn transform(
        &self,
        _subscription: &SubscriptionContext,
        event: &EventOccurrence,
    ) -> Result<Option<EventOccurrence>, McpError> {
        Ok(Some(event.clone()))
    }
}

/// A poll-backed event source.
#[async_trait]
pub trait EventSource: EventHooks + Send + Sync {
    /// Read events after `request.cursor`.
    ///
    /// # Errors
    /// `NotFound`, `Forbidden`, `Unsupported`, or a source-specific failure.
    async fn poll(&self, request: SourceRequest) -> Result<PollBatch, McpError>;

    /// Whether this source can resume from a cursor. A `false` answer makes
    /// every cursor `null` and every `truncated` flag `false` on the wire.
    ///
    /// The emit-only ring is replay-capable within the current process, so
    /// Emit-only sources and [`HooksOnly`] keep the default `true`. Their cursors
    /// and buffered events do not survive a server restart.
    fn supports_replay(&self) -> bool {
        true
    }

    /// Whether this source has a poll function. `false` selects the
    /// extension's emit-only ring buffer for poll delivery.
    fn poll_backed(&self) -> bool {
        true
    }
}

/// The hooks of an event type registered without a source.
#[derive(Debug, Default)]
pub(crate) struct EmitOnly;

#[async_trait]
impl EventHooks for EmitOnly {}

#[async_trait]
impl EventSource for EmitOnly {
    async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
        Err(McpError::internal(
            "emit-only event type has no poll function",
        ))
    }

    fn poll_backed(&self) -> bool {
        false
    }
}

/// Convenience: an [`EventHooks`] implementation can be used as an
/// emit-only source by wrapping it.
#[derive(Clone)]
pub struct HooksOnly<H: EventHooks>(pub H);

impl<H: EventHooks + core::fmt::Debug> core::fmt::Debug for HooksOnly<H> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("HooksOnly").field(&self.0).finish()
    }
}

#[async_trait]
impl<H: EventHooks + Send + Sync + 'static> EventHooks for HooksOnly<H> {
    async fn authorize(&self, subscription: &SubscriptionContext) -> Result<(), McpError> {
        self.0.authorize(subscription).await
    }

    async fn on_subscribe(&self, subscription: &SubscriptionContext) {
        self.0.on_subscribe(subscription).await;
    }

    async fn on_unsubscribe(&self, subscription: &SubscriptionContext) {
        self.0.on_unsubscribe(subscription).await;
    }

    async fn matches(&self, subscription: &SubscriptionContext, event: &EventOccurrence) -> bool {
        self.0.matches(subscription, event).await
    }

    async fn transform(
        &self,
        subscription: &SubscriptionContext,
        event: &EventOccurrence,
    ) -> Result<Option<EventOccurrence>, McpError> {
        self.0.transform(subscription, event).await
    }
}

#[async_trait]
impl<H: EventHooks + Send + Sync + 'static> EventSource for HooksOnly<H> {
    async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
        Err(McpError::internal(
            "emit-only event type has no poll function",
        ))
    }

    fn poll_backed(&self) -> bool {
        false
    }
}

/// Keep `Value` in this module's public signature docs.
#[allow(dead_code)]
fn _json_value(_: &Value) {}
