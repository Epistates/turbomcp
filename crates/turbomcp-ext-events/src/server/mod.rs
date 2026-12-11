//! The server half of the Events extension.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use turbomcp_core::{
    JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpError,
    ObservedHeaders, RequestContext, RequestId, meta,
};
use turbomcp_server::{Extension, ExtensionRequest, SubscribeOutcome};
use turbomcp_service::{Peer, spi};

use crate::errors;
use crate::wire::{
    ActiveParams, Arguments, DeliveryMode, EVENTS_LIST, EVENTS_POLL, EVENTS_STREAM,
    EVENTS_SUBSCRIBE, EVENTS_UNSUBSCRIBE, EXTENSION_ID, EmptyResult, EventOccurrence, EventType,
    HeartbeatParams, ListEventsParams, ListEventsResult, NOTIFICATIONS_EVENTS_ACTIVE,
    NOTIFICATIONS_EVENTS_ERROR, NOTIFICATIONS_EVENTS_EVENT, NOTIFICATIONS_EVENTS_HEARTBEAT,
    NOTIFICATIONS_EVENTS_LIST_CHANGED, NOTIFICATIONS_EVENTS_TERMINATED, PollParams, PollResult,
    RESULT_TYPE_COMPLETE, StreamErrorParams, StreamEventsResult, StreamParams, SubscribeParams,
    UnsubscribeParams,
};

mod cursor;
pub mod hooks;
mod webhook;

pub use hooks::{
    EventHooks, EventSource, HooksOnly, PollBatch, PollContext, SourceRequest, SubscriptionContext,
};
pub use webhook::{WebhookConfig, WebhookRetry};

use cursor::{Ring, now_rfc3339};
use hooks::EmitOnly;
use webhook::{PreparedSubscribe, WebhookService, parse_callback_url};

/// Why an Events extension configuration is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EventsConfigError {
    /// Two event types share a name.
    #[error("event type `{0}` is registered twice")]
    DuplicateEvent(String),
    /// A source was attached to an event type that was never registered.
    #[error("a source names unknown event type `{0}`")]
    UnknownSource(String),
    /// No delivery mode remains after intersecting the descriptor with the
    /// configured transports/features.
    #[error("event type `{0}` has no usable delivery modes")]
    NoDeliveryModes(String),
    /// A JSON Schema could not be compiled.
    #[error("event type `{name}` has an invalid {feature} schema: {reason}")]
    InvalidSchema {
        /// Event type name.
        name: String,
        /// `input` or `payload`.
        feature: &'static str,
        /// Compiler diagnostic.
        reason: String,
    },
    /// An `x-mcp-header` annotation cannot be honored by the transport.
    #[error("event type `{name}` has an invalid x-mcp-header annotation: {reason}")]
    InvalidHeaderParam {
        /// Event type name.
        name: String,
        /// Annotation diagnostic.
        reason: String,
    },
    /// The configured heartbeat minimum exceeds the maximum.
    #[error("heartbeat minimum {min:?} exceeds maximum {max:?}")]
    InvalidHeartbeatBounds {
        /// Requested minimum.
        min: Duration,
        /// Requested maximum.
        max: Duration,
    },
}

pub(crate) struct RegisteredEvent {
    descriptor: EventType,
    source: Arc<dyn EventSource>,
    header_params: Vec<spi::mcp_headers::HeaderParam>,
    #[cfg(feature = "schema-validation")]
    input_validator: Arc<jsonschema::Validator>,
    #[cfg(feature = "schema-validation")]
    payload_validator: Arc<jsonschema::Validator>,
    ring: Mutex<Ring>,
}

/// An emit-only ring snapshot request carried into webhook registration.
pub(crate) struct RingReplay {
    pub(crate) event: Arc<RegisteredEvent>,
    pub(crate) epoch: u64,
    pub(crate) name: String,
    pub(crate) cursor: Option<String>,
    pub(crate) max_age_ms: Option<u64>,
}

impl RegisteredEvent {
    fn descriptor(&self) -> EventType {
        self.descriptor.clone()
    }
}

struct Registry {
    events: BTreeMap<String, Arc<RegisteredEvent>>,
}

impl Registry {
    fn get(&self, name: &str) -> Option<Arc<RegisteredEvent>> {
        self.events.get(name).cloned()
    }
}

struct Listener {
    peer: Peer,
    subscription_id: RequestId,
}

#[derive(Clone)]
struct PushSubscriber {
    name: String,
    source: Arc<dyn EventSource>,
    subscription: SubscriptionContext,
    tx: mpsc::UnboundedSender<PushCommand>,
}

#[derive(Clone, Debug)]
enum PushCommand {
    Event(EventOccurrence),
    Error(JsonRpcError),
    Terminate(JsonRpcError),
}

struct Lease {
    expires_at: tokio::time::Instant,
    source: Arc<dyn EventSource>,
    subscription: SubscriptionContext,
}

struct Inner {
    registry: Mutex<Registry>,
    listeners: Mutex<HashMap<String, Listener>>,
    push: Mutex<HashMap<String, PushSubscriber>>,
    leases: Mutex<HashMap<String, Lease>>,
    /// Orders emit-only snapshots against subscription registration. It is
    /// held only for synchronous ring/map work; subscription hooks run under
    /// their own per-subscription gate.
    delivery_gate: Arc<tokio::sync::Mutex<()>>,
    webhooks: Option<Arc<WebhookService>>,
    epoch: u64,
    list_changed: bool,
    page_size: usize,
    poll_lease_ttl: Duration,
    heartbeat_default: Duration,
    heartbeat_min: Duration,
    heartbeat_max: Duration,
    push_poll_interval: Duration,
    max_push_subscriptions: usize,
    max_poll_leases: usize,
    emit_max_events: usize,
    emit_max_age: Option<Duration>,
    reaper_started: AtomicBool,
}

/// The Events extension.
#[derive(Clone)]
pub struct EventsExtension {
    inner: Arc<Inner>,
}

impl core::fmt::Debug for EventsExtension {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventsExtension")
            .field("event_types", &self.inner.registry.lock().events.len())
            .field("list_changed", &self.inner.list_changed)
            .field("webhooks", &self.inner.webhooks.is_some())
            .finish_non_exhaustive()
    }
}

impl EventsExtension {
    /// Start a builder.
    #[must_use]
    pub fn builder() -> EventsExtensionBuilder {
        EventsExtensionBuilder::default()
    }

    /// A builder with no event types, for dynamic registration.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed empty configuration is rejected, which is an
    /// internal invariant violation.
    #[must_use]
    pub fn empty() -> Self {
        Self::builder()
            .build()
            .expect("an empty Events configuration is valid")
    }

    /// The event types currently advertised.
    #[must_use]
    pub fn event_types(&self) -> Vec<EventType> {
        self.inner
            .registry
            .lock()
            .events
            .values()
            .map(|event| event.descriptor())
            .collect()
    }

    /// Emit an occurrence. It is appended to the emit-only ring (when the
    /// event type has one) and fanned out to matching push and webhook
    /// subscriptions. The server assigns an id only when the author did not.
    ///
    /// # Errors
    /// `NotFound` for an unknown event type, or an invalid payload.
    pub async fn emit(&self, mut event: EventOccurrence) -> Result<(), McpError> {
        let registered = self
            .inner
            .registry
            .lock()
            .get(&event.name)
            .ok_or_else(|| errors::not_found("event", "unknown event type"))?;
        if event.event_id.is_empty() {
            event.event_id = format!("evt_{}", random_id());
        }
        if event.timestamp.is_empty() {
            event.timestamp = now_rfc3339();
        }
        validate_payload(&registered, &event)?;

        let emit_only = !registered.source.poll_backed();
        let mut broadcast = event;
        // The gate makes the ring append, the push snapshot, and the webhook
        // snapshot atomic with respect to subscription registration. Either
        // an emit is replayed by a subscription registered after it, or the
        // subscription is in this snapshot; never neither, never both.
        let (push_targets, webhook_targets) = {
            let _gate = self.inner.delivery_gate.lock().await;
            if emit_only {
                let seq = registered.ring.lock().append(broadcast.clone());
                broadcast.cursor = Some(cursor::Cursor::encode(
                    self.inner.epoch,
                    &broadcast.name,
                    seq,
                ));
            }
            let push_targets = self
                .inner
                .push
                .lock()
                .iter()
                .filter(|(_, subscriber)| subscriber.name == broadcast.name)
                .map(|(key, subscriber)| {
                    (
                        key.clone(),
                        PushSubscriber {
                            name: subscriber.name.clone(),
                            source: Arc::clone(&subscriber.source),
                            subscription: subscriber.subscription.clone(),
                            tx: subscriber.tx.clone(),
                        },
                    )
                })
                .collect();
            let webhook_targets = self
                .inner
                .webhooks
                .as_ref()
                .map(|webhooks| webhooks.targets_for(&broadcast.name))
                .unwrap_or_default();
            (push_targets, webhook_targets)
        };

        self.fanout_push(push_targets, broadcast.clone()).await;
        if let Some(webhooks) = &self.inner.webhooks {
            for subscription in webhook_targets {
                let id = subscription.id.clone();
                match subscription.source.authorize(&subscription.context).await {
                    Ok(()) => {}
                    Err(error) => {
                        webhooks.terminate(&id, errors::wire_error(&error)).await;
                        continue;
                    }
                }
                let matched = subscription
                    .source
                    .matches(&subscription.context, &broadcast)
                    .await;
                if !matched {
                    continue;
                }
                let transformed = match subscription
                    .source
                    .transform(&subscription.context, &broadcast)
                    .await
                {
                    Ok(Some(event)) => event,
                    Ok(None) => continue,
                    Err(error) => {
                        webhooks.terminate(&id, errors::wire_error(&error)).await;
                        continue;
                    }
                };
                let mut outbound = transformed;
                if outbound.cursor.is_none() {
                    outbound.cursor = broadcast.cursor.clone();
                }
                let _enqueue = subscription.enqueue_gate.lock().await;
                subscription.enqueue(outbound, webhooks.config().max_pending_per_subscription);
            }
        }
        Ok(())
    }

    async fn fanout_push(
        &self,
        subscribers: Vec<(String, PushSubscriber)>,
        occurrence: EventOccurrence,
    ) {
        for (key, subscriber) in subscribers {
            match subscriber.source.authorize(&subscriber.subscription).await {
                Ok(()) => {}
                Err(error) => {
                    let _ = subscriber
                        .tx
                        .send(PushCommand::Terminate(errors::wire_error(&error)));
                    self.inner.push.lock().remove(&key);
                    continue;
                }
            }
            if !subscriber
                .source
                .matches(&subscriber.subscription, &occurrence)
                .await
            {
                continue;
            }
            match subscriber
                .source
                .transform(&subscriber.subscription, &occurrence)
                .await
            {
                Ok(Some(mut event)) => {
                    if !subscriber.source.supports_replay() {
                        event.cursor = None;
                    }
                    let _ = subscriber.tx.send(PushCommand::Event(event));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = subscriber
                        .tx
                        .send(PushCommand::Error(errors::wire_error(&error)));
                }
            }
        }
    }

    /// Add or replace an event type. Purely additive schema changes keep
    /// existing subscriptions; a removed type or an incompatible schema ends
    /// them with the specified termination error.
    ///
    /// # Errors
    /// An invalid schema.
    pub async fn upsert_event(&self, event: EventType) -> Result<(), EventsConfigError> {
        let previous = self.inner.registry.lock().get(&event.name);
        let source = previous
            .as_ref()
            .map(|existing| Arc::clone(&existing.source));
        let replacement = self.register(event, source)?;
        let Some(previous) = previous else {
            self.inner.registry.lock().events.insert(
                replacement.descriptor.name.clone(),
                Arc::clone(&replacement),
            );
            self.notify_list_changed().await;
            return Ok(());
        };
        if previous.descriptor == replacement.descriptor {
            return Ok(());
        }
        // Keep the replay window and its cursors across descriptor updates;
        // only the event's contract changes.
        *replacement.ring.lock() = previous.ring.lock().clone();
        self.inner.registry.lock().events.insert(
            replacement.descriptor.name.clone(),
            Arc::clone(&replacement),
        );
        self.notify_list_changed().await;

        let input_change = schema_change(
            &previous.descriptor.input_schema,
            &replacement.descriptor.input_schema,
        );
        let payload_change = schema_change(
            &previous.descriptor.payload_schema,
            &replacement.descriptor.payload_schema,
        );
        let removed_push = previous.descriptor.supports(DeliveryMode::Push)
            && !replacement.descriptor.supports(DeliveryMode::Push);
        let removed_webhook = previous.descriptor.supports(DeliveryMode::Webhook)
            && !replacement.descriptor.supports(DeliveryMode::Webhook);
        if !matches!(
            input_change,
            SchemaChange::Unchanged | SchemaChange::Additive
        ) || !matches!(
            payload_change,
            SchemaChange::Unchanged | SchemaChange::Additive
        ) || removed_push
            || removed_webhook
        {
            let feature = if input_change == SchemaChange::Breaking {
                "inputSchema"
            } else {
                "payloadSchema"
            };
            let error = if removed_push || removed_webhook {
                errors::unsupported_delivery(if removed_push { "push" } else { "webhook" })
            } else {
                errors::schema_changed(feature)
            };
            self.terminate_event(&replacement.descriptor.name, errors::wire_error(&error))
                .await;
        }
        Ok(())
    }

    /// Remove an event type, terminating its push and webhook subscriptions.
    /// Returns whether it existed.
    pub async fn remove_event(&self, name: &str) -> bool {
        if self.inner.registry.lock().events.remove(name).is_none() {
            return false;
        }
        let error = errors::wire_error(&errors::not_found("event", "event type was removed"));
        self.terminate_event(name, error).await;
        self.notify_list_changed().await;
        true
    }

    async fn terminate_event(&self, name: &str, error: JsonRpcError) {
        let push: Vec<String> = self
            .inner
            .push
            .lock()
            .iter()
            .filter(|(_, subscriber)| subscriber.name == name)
            .map(|(key, _)| key.clone())
            .collect();
        for key in push {
            let subscriber = self.inner.push.lock().remove(&key);
            if let Some(subscriber) = subscriber {
                let _ = subscriber.tx.send(PushCommand::Terminate(error.clone()));
                subscriber
                    .source
                    .on_unsubscribe(&subscriber.subscription)
                    .await;
            }
        }
        if let Some(webhooks) = &self.inner.webhooks {
            for id in webhooks.ids() {
                let Some(subscription) = webhooks.get(&id) else {
                    continue;
                };
                if subscription.name == name {
                    webhooks.terminate(&id, error.clone()).await;
                }
            }
        }
    }

    async fn notify_list_changed(&self) {
        if !self.inner.list_changed {
            return;
        }
        let listeners: Vec<Listener> = self
            .inner
            .listeners
            .lock()
            .values()
            .map(|listener| Listener {
                peer: listener.peer.clone(),
                subscription_id: listener.subscription_id.clone(),
            })
            .collect();
        for listener in listeners {
            let params = json!({
                "_meta": { meta::keys::SUBSCRIPTION_ID: subscription_id_value(&listener.subscription_id) }
            });
            let note = JsonRpcNotification::new(NOTIFICATIONS_EVENTS_LIST_CHANGED, Some(params));
            if listener.peer.send(note.into()).await.is_err() {
                let key = listener_key(listener.peer.id(), &listener.subscription_id);
                self.inner.listeners.lock().remove(&key);
            }
        }
    }

    fn register(
        &self,
        mut event: EventType,
        source: Option<Arc<dyn EventSource>>,
    ) -> Result<Arc<RegisteredEvent>, EventsConfigError> {
        if self.inner.webhooks.is_none() {
            event.delivery.retain(|mode| *mode != DeliveryMode::Webhook);
        }
        event.delivery.dedup();
        if event.delivery.is_empty() {
            return Err(EventsConfigError::NoDeliveryModes(event.name));
        }
        let header_params = spi::mcp_headers::header_params_from_schema(&event.input_schema)
            .map_err(|reason| EventsConfigError::InvalidHeaderParam {
                name: event.name.clone(),
                reason,
            })?;
        let source = source.unwrap_or_else(|| Arc::new(EmitOnly));
        Ok(Arc::new(RegisteredEvent {
            header_params,
            #[cfg(feature = "schema-validation")]
            input_validator: compile_schema(&event.name, "input", &event.input_schema)?,
            #[cfg(feature = "schema-validation")]
            payload_validator: compile_schema(&event.name, "payload", &event.payload_schema)?,
            ring: Mutex::new(Ring::new(
                self.inner.epoch,
                event.name.clone(),
                self.inner.emit_max_events,
                self.inner.emit_max_age,
            )),
            descriptor: event,
            source,
        }))
    }

    fn ensure_reaper(&self) {
        if self.inner.reaper_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.inner.reaper_started.store(false, Ordering::Release);
            return;
        };
        let inner = Arc::clone(&self.inner);
        runtime.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            loop {
                ticker.tick().await;
                let now = tokio::time::Instant::now();
                let expired: Vec<Lease> = {
                    let mut leases = inner.leases.lock();
                    let keys: Vec<String> = leases
                        .iter()
                        .filter(|(_, lease)| lease.expires_at <= now)
                        .map(|(key, _)| key.clone())
                        .collect();
                    keys.into_iter()
                        .filter_map(|key| leases.remove(&key))
                        .collect()
                };
                for lease in expired {
                    lease.source.on_unsubscribe(&lease.subscription).await;
                }
                if Arc::strong_count(&inner) == 1 {
                    break;
                }
            }
        });
    }

    fn list(&self, params: ListEventsParams) -> Result<ListEventsResult, McpError> {
        let events: Vec<EventType> = self
            .inner
            .registry
            .lock()
            .events
            .values()
            .map(|event| event.descriptor())
            .collect();
        let start = decode_page(params.cursor.as_deref(), events.len())?;
        let end = start.saturating_add(self.inner.page_size).min(events.len());
        Ok(ListEventsResult {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            events: events[start..end].to_vec(),
            next_cursor: (end < events.len()).then(|| format!("v1:{end}")),
        })
    }

    async fn poll(
        &self,
        params: PollParams,
        context: &RequestContext,
    ) -> Result<PollResult, McpError> {
        let event = self.event_for(&params.name, DeliveryMode::Poll)?;
        validate_arguments(&event, &params.arguments)?;
        check_header_mirrors(context, &event.header_params, &params.arguments)?;
        let subscription = SubscriptionContext {
            name: params.name.clone(),
            arguments: params.arguments.clone(),
            principal: context.identity.principal_key(),
            subscription_id: None,
            request: context.clone(),
        };
        event.source.authorize(&subscription).await?;
        self.renew_lease(&event, &subscription).await?;

        if !event.source.poll_backed() {
            let read = event
                .ring
                .lock()
                .read(
                    params.cursor.as_deref(),
                    params.max_age_ms,
                    params.max_events,
                )
                .map_err(|_| McpError::invalid_params("invalid event cursor"))?;
            let mut events = Vec::new();
            let shaped = shape_ring_replay(
                &event.source,
                &subscription,
                read.events,
                self.inner.epoch,
                &params.name,
            )
            .await;
            for result in shaped {
                match result {
                    Ok(mut event) => {
                        // Poll carries the position at the result level.
                        event.cursor = None;
                        events.push(event);
                    }
                    Err(error) => return Err(error),
                }
            }
            return Ok(PollResult {
                result_type: RESULT_TYPE_COMPLETE.to_owned(),
                events,
                cursor: read.cursor,
                truncated: read.truncated,
                has_more: read.has_more,
                next_poll_ms: self.inner.push_poll_interval.as_millis() as u64,
            });
        }

        let batch = event
            .source
            .poll(SourceRequest {
                name: params.name.clone(),
                arguments: params.arguments.clone(),
                cursor: params.cursor,
                max_age_ms: params.max_age_ms,
                max_events: params.max_events,
                request: context.clone(),
            })
            .await?;
        let mut result = batch.into_result(RESULT_TYPE_COMPLETE);
        if !event.source.supports_replay() {
            result.cursor = None;
            result.truncated = false;
            for event in &mut result.events {
                event.cursor = None;
            }
        }
        Ok(result)
    }

    async fn renew_lease(
        &self,
        event: &Arc<RegisteredEvent>,
        subscription: &SubscriptionContext,
    ) -> Result<(), McpError> {
        self.ensure_reaper();
        let key = lease_key(subscription);
        let now = tokio::time::Instant::now();
        let existing = self.inner.leases.lock().get(&key).is_some();
        if existing {
            if let Some(lease) = self.inner.leases.lock().get_mut(&key) {
                lease.expires_at = now + self.inner.poll_lease_ttl;
            }
            return Ok(());
        }
        if self.inner.leases.lock().len() >= self.inner.max_poll_leases {
            return Err(errors::resource_exhausted(
                "subscriptions",
                Some(self.inner.max_poll_leases),
            ));
        }
        event.source.on_subscribe(subscription).await;
        enum Admission {
            Renewed,
            Full,
            Inserted,
        }
        let admission = {
            let mut leases = self.inner.leases.lock();
            // Re-check under the same lock that inserts: the first check is
            // only a fast path, and concurrent polls may have filled the
            // table.
            if let Some(lease) = leases.get_mut(&key) {
                lease.expires_at = now + self.inner.poll_lease_ttl;
                Admission::Renewed
            } else if leases.len() >= self.inner.max_poll_leases {
                Admission::Full
            } else {
                leases.insert(
                    key,
                    Lease {
                        expires_at: now + self.inner.poll_lease_ttl,
                        source: Arc::clone(&event.source),
                        subscription: subscription.clone(),
                    },
                );
                Admission::Inserted
            }
        };
        match admission {
            Admission::Inserted => Ok(()),
            Admission::Renewed => {
                event.source.on_unsubscribe(subscription).await;
                Ok(())
            }
            Admission::Full => {
                event.source.on_unsubscribe(subscription).await;
                Err(errors::resource_exhausted(
                    "subscriptions",
                    Some(self.inner.max_poll_leases),
                ))
            }
        }
    }

    fn event_for(&self, name: &str, mode: DeliveryMode) -> Result<Arc<RegisteredEvent>, McpError> {
        let event = self
            .inner
            .registry
            .lock()
            .get(name)
            .ok_or_else(|| errors::not_found("event", "unknown event type"))?;
        if !event.descriptor.supports(mode) {
            return Err(errors::unsupported_delivery(mode.as_str()));
        }
        Ok(event)
    }

    fn insert_push(&self, key: String, subscriber: PushSubscriber) -> Result<(), McpError> {
        let mut push = self.inner.push.lock();
        if push.len() >= self.inner.max_push_subscriptions {
            return Err(errors::resource_exhausted(
                "subscriptions",
                Some(self.inner.max_push_subscriptions),
            ));
        }
        push.insert(key, subscriber);
        Ok(())
    }

    fn heartbeat(&self, requested: Option<u64>) -> Duration {
        let requested = requested
            .map(Duration::from_millis)
            .unwrap_or(self.inner.heartbeat_default);
        requested.clamp(self.inner.heartbeat_min, self.inner.heartbeat_max)
    }

    async fn stream(
        &self,
        request: JsonRpcRequest,
        context: RequestContext,
    ) -> Result<Value, McpError> {
        let params: StreamParams = parse(request.params.clone().unwrap_or(Value::Null))?;
        let event = self.event_for(&params.name, DeliveryMode::Push)?;
        validate_arguments(&event, &params.arguments)?;
        check_header_mirrors(&context, &event.header_params, &params.arguments)?;
        if self.inner.push.lock().len() >= self.inner.max_push_subscriptions {
            return Err(errors::resource_exhausted(
                "subscriptions",
                Some(self.inner.max_push_subscriptions),
            ));
        }
        let peer = context.extensions.get::<Peer>().cloned().ok_or_else(|| {
            McpError::invalid_request("events/stream requires a streaming transport")
        })?;
        let subscription = SubscriptionContext {
            name: params.name.clone(),
            arguments: params.arguments.clone(),
            principal: context.identity.principal_key(),
            subscription_id: Some(request.id.clone()),
            request: context.clone(),
        };
        event.source.authorize(&subscription).await?;
        event.source.on_subscribe(&subscription).await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let key = push_key(peer.id(), &request.id);
        let heartbeat = self.heartbeat(params.heartbeat_ms);
        let heartbeat_ms = heartbeat.as_millis() as u64;
        let mut cursor = params.cursor.clone();
        let mut truncated;
        let mut initial_events: Vec<EventOccurrence> = Vec::new();
        let mut initial_errors: Vec<JsonRpcError> = Vec::new();
        if event.source.poll_backed() {
            let subscriber = PushSubscriber {
                name: params.name.clone(),
                source: Arc::clone(&event.source),
                subscription: subscription.clone(),
                tx,
            };
            if let Err(error) = self.insert_push(key.clone(), subscriber) {
                event.source.on_unsubscribe(&subscription).await;
                return Err(error);
            }
            let batch = event
                .source
                .poll(SourceRequest {
                    name: params.name.clone(),
                    arguments: params.arguments.clone(),
                    cursor: params.cursor.clone(),
                    max_age_ms: params.max_age_ms,
                    max_events: None,
                    request: context.clone(),
                })
                .await;
            match batch {
                Ok(batch) => {
                    // The active cursor is the position the stream starts
                    // from. Replayed events carry their own positions.
                    if params.cursor.is_none() || batch.truncated {
                        cursor = batch.cursor.clone();
                    }
                    truncated = batch.truncated;
                    let last = batch.events.len().saturating_sub(1);
                    for (index, mut occurrence) in batch.events.into_iter().enumerate() {
                        if occurrence.cursor.is_none() && index == last {
                            occurrence.cursor = batch.cursor.clone();
                        }
                        initial_events.push(occurrence);
                    }
                }
                Err(error) => {
                    self.inner.push.lock().remove(&key);
                    event.source.on_unsubscribe(&subscription).await;
                    return Err(error);
                }
            }
        } else {
            let subscriber = PushSubscriber {
                name: params.name.clone(),
                source: Arc::clone(&event.source),
                subscription: subscription.clone(),
                tx,
            };
            let raw;
            {
                let _gate = self.inner.delivery_gate.lock().await;
                if let Err(error) = self.insert_push(key.clone(), subscriber) {
                    event.source.on_unsubscribe(&subscription).await;
                    return Err(error);
                }
                let read =
                    event
                        .ring
                        .lock()
                        .read(params.cursor.as_deref(), params.max_age_ms, None);
                match read {
                    Ok(read) => {
                        if params.cursor.is_none() || read.truncated {
                            cursor = read.cursor.clone();
                        }
                        truncated = read.truncated;
                        raw = read.events;
                    }
                    Err(_) => {
                        self.inner.push.lock().remove(&key);
                        event.source.on_unsubscribe(&subscription).await;
                        return Err(McpError::invalid_params("invalid event cursor"));
                    }
                }
            }
            let shaped = shape_ring_replay(
                &event.source,
                &subscription,
                raw,
                self.inner.epoch,
                &params.name,
            )
            .await;
            for result in shaped {
                match result {
                    Ok(occurrence) => initial_events.push(occurrence),
                    Err(error) => initial_errors.push(errors::wire_error(&error)),
                }
            }
        }
        if !event.source.supports_replay() {
            cursor = None;
            truncated = false;
            for occurrence in &mut initial_events {
                occurrence.cursor = None;
            }
        }

        let meta = subscription_meta(&request.id);
        let active = ActiveParams {
            cursor: cursor.clone(),
            truncated,
            heartbeat_ms,
            meta: meta.clone(),
        };
        if !send_notification(
            &peer,
            NOTIFICATIONS_EVENTS_ACTIVE,
            serde_json::to_value(active).unwrap_or(Value::Null),
        )
        .await
        {
            self.inner.push.lock().remove(&key);
            event.source.on_unsubscribe(&subscription).await;
            return Ok(stream_result(&request.id));
        }

        let mut last_sent = tokio::time::Instant::now();
        for error in initial_errors {
            let params = StreamErrorParams {
                error,
                meta: meta.clone(),
            };
            if !send_notification(
                &peer,
                NOTIFICATIONS_EVENTS_ERROR,
                serde_json::to_value(params).unwrap_or(Value::Null),
            )
            .await
            {
                self.inner.push.lock().remove(&key);
                event.source.on_unsubscribe(&subscription).await;
                return Ok(stream_result(&request.id));
            }
            last_sent = tokio::time::Instant::now();
        }
        for occurrence in initial_events {
            if let Some(next) = occurrence.cursor.as_ref() {
                cursor = Some(next.clone());
            }
            if !send_event(&peer, &request.id, &occurrence).await {
                self.inner.push.lock().remove(&key);
                event.source.on_unsubscribe(&subscription).await;
                return Ok(stream_result(&request.id));
            }
            last_sent = tokio::time::Instant::now();
        }

        let mut heartbeat_tick = tokio::time::interval(heartbeat);
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut poll_delay = self.inner.push_poll_interval;
        let mut next_poll = tokio::time::Instant::now() + poll_delay;
        'stream: loop {
            tokio::select! {
                biased;
                _ = context.cancellation.cancelled() => break,
                command = rx.recv() => {
                    match command {
                        Some(PushCommand::Event(occurrence)) => {
                            if let Some(next) = occurrence.cursor.as_ref() {
                                cursor = Some(next.clone());
                            }
                            if !send_event(&peer, &request.id, &occurrence).await { break; }
                            last_sent = tokio::time::Instant::now();
                        }
                        Some(PushCommand::Error(error)) => {
                            let params = StreamErrorParams { error, meta: meta.clone() };
                            if !send_notification(&peer, NOTIFICATIONS_EVENTS_ERROR, serde_json::to_value(params).unwrap_or(Value::Null)).await { break; }
                            last_sent = tokio::time::Instant::now();
                        }
                        Some(PushCommand::Terminate(error)) => {
                            let params = StreamErrorParams { error, meta: meta.clone() };
                            let _ = send_notification(&peer, NOTIFICATIONS_EVENTS_TERMINATED, serde_json::to_value(params).unwrap_or(Value::Null)).await;
                            break;
                        }
                        None => break,
                    }
                }
                _ = heartbeat_tick.tick() => {
                    if last_sent.elapsed() >= heartbeat {
                        let beat = HeartbeatParams { cursor: cursor.clone(), meta: meta.clone() };
                        if !send_notification(&peer, NOTIFICATIONS_EVENTS_HEARTBEAT, serde_json::to_value(beat).unwrap_or(Value::Null)).await { break; }
                        last_sent = tokio::time::Instant::now();
                    }
                }
                _ = tokio::time::sleep_until(next_poll), if event.source.poll_backed() => {
                    let batch = event.source.poll(SourceRequest {
                        name: params.name.clone(),
                        arguments: params.arguments.clone(),
                        cursor: cursor.clone(),
                        max_age_ms: params.max_age_ms,
                        max_events: None,
                        request: context.clone(),
                    }).await;
                    match batch {
                        Ok(batch) => {
                            if batch.truncated {
                                cursor = batch.cursor.clone();
                                let active = ActiveParams { cursor: cursor.clone(), truncated: true, heartbeat_ms, meta: meta.clone() };
                                if !send_notification(&peer, NOTIFICATIONS_EVENTS_ACTIVE, serde_json::to_value(active).unwrap_or(Value::Null)).await { break; }
                                last_sent = tokio::time::Instant::now();
                            } else if let Some(next) = batch.cursor.clone() {
                                cursor = Some(next);
                            }
                            let last = batch.events.len().saturating_sub(1);
                            for (index, mut occurrence) in batch.events.into_iter().enumerate() {
                                if occurrence.cursor.is_none() {
                                    occurrence.cursor = if index == last { cursor.clone() } else { None };
                                }
                                if !send_event(&peer, &request.id, &occurrence).await {
                                    break 'stream;
                                }
                                last_sent = tokio::time::Instant::now();
                            }
                            poll_delay = Duration::from_millis(batch.next_poll_ms.max(100));
                        }
                        Err(error) => {
                            let code = error.jsonrpc_code(&context.protocol_version);
                            if matches!(code, turbomcp_core::codes::FORBIDDEN | turbomcp_core::codes::NOT_FOUND | turbomcp_core::codes::UNSUPPORTED) {
                                let params = StreamErrorParams { error: errors::wire_error(&error), meta: meta.clone() };
                                let _ = send_notification(&peer, NOTIFICATIONS_EVENTS_TERMINATED, serde_json::to_value(params).unwrap_or(Value::Null)).await;
                                break;
                            }
                            let params = StreamErrorParams { error: errors::wire_error(&error), meta: meta.clone() };
                            if !send_notification(&peer, NOTIFICATIONS_EVENTS_ERROR, serde_json::to_value(params).unwrap_or(Value::Null)).await { break; }
                            last_sent = tokio::time::Instant::now();
                        }
                    }
                    next_poll = tokio::time::Instant::now() + poll_delay;
                }
            }
        }

        self.inner.push.lock().remove(&key);
        event.source.on_unsubscribe(&subscription).await;
        Ok(stream_result(&request.id))
    }

    async fn subscribe(
        &self,
        params: SubscribeParams,
        context: &RequestContext,
    ) -> Result<Value, McpError> {
        let Some(webhooks) = &self.inner.webhooks else {
            return Err(errors::unsupported_delivery("webhook"));
        };
        if params.delivery.mode != "webhook" {
            return Err(McpError::invalid_params(
                "events/subscribe delivery.mode must be `webhook`",
            ));
        }
        if !context.identity.is_authenticated() {
            return Err(errors::forbidden(
                "webhook delivery requires an authenticated principal",
            ));
        }
        let event = self.event_for(&params.name, DeliveryMode::Webhook)?;
        validate_arguments(&event, &params.arguments)?;
        check_header_mirrors(context, &event.header_params, &params.arguments)?;
        let url = parse_callback_url(&params.delivery.url, webhooks.config())?;
        let secret = crate::signature::decode_secret(&params.delivery.secret).ok_or_else(|| {
            McpError::invalid_params(
                "delivery.secret must be `whsec_` followed by base64 of 24-64 bytes",
            )
        })?;

        // A refresh reuses the existing subscription's durable position, so
        // do not poll the source again. For a new subscription, resolve the
        // bootstrap position: the source validates its own cursor, and the
        // emit-only ring is snapshotted atomically with registration.
        let existing = webhooks.subscription_for(context, &url, &params.name, &params.arguments);
        let mut initial_events = Vec::new();
        let mut truncated = false;
        let mut initial_cursor = None;
        let mut resume_cursor = None;
        let mut ring_replay = None;
        if existing.is_none() {
            if event.source.poll_backed() {
                let batch = event
                    .source
                    .poll(SourceRequest {
                        name: params.name.clone(),
                        arguments: params.arguments.clone(),
                        cursor: params.cursor.clone(),
                        max_age_ms: params.max_age_ms,
                        max_events: None,
                        request: context.clone(),
                    })
                    .await?;
                truncated = batch.truncated && event.source.supports_replay();
                let last = batch.events.len().saturating_sub(1);
                for (index, mut occurrence) in batch.events.into_iter().enumerate() {
                    if occurrence.cursor.is_none() && index == last {
                        occurrence.cursor = batch.cursor.clone();
                    }
                    initial_events.push(occurrence);
                }
                if event.source.supports_replay() {
                    // The poll loop resumes after the snapshot, while the
                    // response watermark stays at or before the first
                    // unacknowledged initial event.
                    resume_cursor = batch.cursor.clone();
                    initial_cursor = if params.cursor.is_some() {
                        params.cursor.clone()
                    } else {
                        batch.cursor
                    };
                }
            } else {
                ring_replay = Some(RingReplay {
                    event: Arc::clone(&event),
                    epoch: self.inner.epoch,
                    name: params.name.clone(),
                    cursor: params.cursor.clone(),
                    max_age_ms: params.max_age_ms,
                });
            }
        }
        let result = webhooks
            .subscribe(PreparedSubscribe {
                source: Arc::clone(&event.source),
                name: &params.name,
                arguments: params.arguments.clone(),
                context,
                url,
                secret,
                ttl_ms: params.ttl_ms,
                max_age_ms: params.max_age_ms,
                initial_cursor,
                resume_cursor,
                initial_events,
                truncated,
                ring_replay,
            })
            .await?;
        serde_json::to_value(result)
            .map_err(|error| McpError::internal(format!("serialize subscribe result: {error}")))
    }

    async fn unsubscribe(
        &self,
        params: UnsubscribeParams,
        context: &RequestContext,
    ) -> Result<Value, McpError> {
        let Some(webhooks) = &self.inner.webhooks else {
            return Err(errors::unsupported_delivery("webhook"));
        };
        webhooks.unsubscribe(context, params).await?;
        serde_json::to_value(EmptyResult::complete())
            .map_err(|error| McpError::internal(format!("serialize unsubscribe result: {error}")))
    }
}

#[async_trait]
impl Extension for EventsExtension {
    fn id(&self) -> &'static str {
        EXTENSION_ID
    }

    fn settings(&self) -> Value {
        if self.inner.list_changed {
            json!({ "listChanged": true })
        } else {
            json!({})
        }
    }

    fn methods(&self) -> &'static [&'static str] {
        &[
            EVENTS_LIST,
            EVENTS_POLL,
            EVENTS_STREAM,
            EVENTS_SUBSCRIBE,
            EVENTS_UNSUBSCRIBE,
        ]
    }

    fn notification_topics(&self) -> &'static [&'static str] {
        &[
            NOTIFICATIONS_EVENTS_LIST_CHANGED,
            NOTIFICATIONS_EVENTS_ACTIVE,
            NOTIFICATIONS_EVENTS_EVENT,
            NOTIFICATIONS_EVENTS_ERROR,
            NOTIFICATIONS_EVENTS_HEARTBEAT,
            NOTIFICATIONS_EVENTS_TERMINATED,
        ]
    }

    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        let id = request.request.id.clone();
        let version = request.context.protocol_version.clone();
        let method = request.request.method.clone();
        let result: Result<Value, McpError> = match method.as_str() {
            EVENTS_LIST => parse(request.request.params.clone().unwrap_or(Value::Null))
                .and_then(|params| self.list(params))
                .and_then(to_value),
            EVENTS_POLL => {
                let context = request.context.clone();
                async {
                    let params = parse(request.request.params.clone().unwrap_or(Value::Null))?;
                    self.poll(params, &context).await
                }
                .await
                .and_then(to_value)
            }
            EVENTS_STREAM => {
                // A push subscription is a long-lived request. It must not
                // consume the transport's general concurrent-request slot;
                // the stream budget still applies.
                if let Some(admission) = request.context.extensions.get::<spi::Admission>().cloned()
                {
                    drop(admission.take());
                }
                self.stream(request.request, request.context).await
            }
            EVENTS_SUBSCRIBE => {
                let context = request.context.clone();
                async {
                    let params = parse(request.request.params.clone().unwrap_or(Value::Null))?;
                    self.subscribe(params, &context).await
                }
                .await
                .and_then(to_value)
            }
            EVENTS_UNSUBSCRIBE => {
                let context = request.context.clone();
                async {
                    let params = parse(request.request.params.clone().unwrap_or(Value::Null))?;
                    self.unsubscribe(params, &context).await
                }
                .await
                .and_then(to_value)
            }
            _ => Err(McpError::method_not_found(method)),
        };
        match result {
            Ok(value) => JsonRpcResponse::success(id, value).into(),
            Err(error) => JsonRpcResponse::error(id, error.to_jsonrpc_error(&version)).into(),
        }
    }

    async fn on_subscribe(
        &self,
        _peer: &Peer,
        _subscription_id: &RequestId,
        notifications: &Value,
        client_declared: bool,
        _context: &RequestContext,
    ) -> SubscribeOutcome {
        if !client_declared {
            return SubscribeOutcome::NotApplicable;
        }
        let wanted = notifications
            .get("eventsListChanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if wanted && self.inner.list_changed {
            SubscribeOutcome::Subscribed(json!({ "eventsListChanged": true }))
        } else {
            SubscribeOutcome::NotApplicable
        }
    }

    async fn activate(
        &self,
        peer: &Peer,
        subscription_id: &RequestId,
        _accepted: &Value,
        _context: &RequestContext,
    ) {
        let key = listener_key(peer.id(), subscription_id);
        self.inner.listeners.lock().insert(
            key,
            Listener {
                peer: peer.clone(),
                subscription_id: subscription_id.clone(),
            },
        );
    }

    fn on_unsubscribe(
        &self,
        connection: &turbomcp_core::ConnectionId,
        subscription_id: &RequestId,
    ) {
        let key = listener_key(connection, subscription_id);
        self.inner.listeners.lock().remove(&key);
    }
}

/// Builder for [`EventsExtension`].
#[derive(Default)]
pub struct EventsExtensionBuilder {
    events: Vec<(EventType, Option<Arc<dyn EventSource>>)>,
    sources: Vec<(String, Arc<dyn EventSource>)>,
    list_changed: bool,
    page_size: usize,
    poll_lease_ttl: Duration,
    heartbeat_default: Duration,
    heartbeat_min: Duration,
    heartbeat_max: Duration,
    push_poll_interval: Duration,
    max_push_subscriptions: usize,
    max_poll_leases: usize,
    emit_max_events: usize,
    emit_max_age: Option<Duration>,
    webhook: Option<WebhookConfig>,
}

impl core::fmt::Debug for EventsExtensionBuilder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventsExtensionBuilder")
            .field("events", &self.events.len())
            .field("webhooks", &self.webhook.is_some())
            .finish_non_exhaustive()
    }
}

impl EventsExtensionBuilder {
    /// Register an emit-only event type (poll served from the bounded ring).
    #[must_use]
    pub fn event(mut self, event: EventType) -> Self {
        self.events.push((event, None));
        self
    }

    /// Register a poll-backed event source and its descriptor.
    #[must_use]
    pub fn event_source(mut self, event: EventType, source: Arc<dyn EventSource>) -> Self {
        self.events.push((event, Some(source)));
        self
    }

    /// Attach a source to an already registered event type.
    #[must_use]
    pub fn source(mut self, name: impl Into<String>, source: Arc<dyn EventSource>) -> Self {
        self.sources.push((name.into(), source));
        self
    }

    /// Enable or disable `notifications/events/list_changed`.
    #[must_use]
    pub fn with_list_changed(mut self, enabled: bool) -> Self {
        self.list_changed = enabled;
        self
    }

    /// Maximum `events/list` page size (default 50).
    #[must_use]
    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    /// Poll lease lifetime (default 5 minutes).
    #[must_use]
    pub fn with_poll_lease_ttl(mut self, ttl: Duration) -> Self {
        self.poll_lease_ttl = ttl;
        self
    }

    /// Heartbeat bounds and default for push streams (default 30s).
    #[must_use]
    pub fn with_heartbeat_bounds(
        mut self,
        min: Duration,
        default: Duration,
        max: Duration,
    ) -> Self {
        self.heartbeat_min = min;
        self.heartbeat_default = default;
        self.heartbeat_max = max;
        self
    }

    /// Default interval between source polls for push subscriptions.
    #[must_use]
    pub fn with_push_poll_interval(mut self, interval: Duration) -> Self {
        self.push_poll_interval = interval;
        self
    }

    /// Enable webhook delivery.
    #[must_use]
    pub fn with_webhook(mut self, config: WebhookConfig) -> Self {
        self.webhook = Some(config);
        self
    }

    /// Emit-only ring bounds: count and optional maximum age.
    #[must_use]
    pub fn with_emit_buffer(mut self, max_events: usize, max_age: Option<Duration>) -> Self {
        self.emit_max_events = max_events.max(1);
        self.emit_max_age = max_age;
        self
    }

    /// Maximum concurrent push streams (default 1024).
    #[must_use]
    pub fn with_max_push_subscriptions(mut self, max: usize) -> Self {
        self.max_push_subscriptions = max;
        self
    }

    /// Maximum concurrent poll leases (default 4096).
    #[must_use]
    pub fn with_max_poll_leases(mut self, max: usize) -> Self {
        self.max_poll_leases = max;
        self
    }

    /// Validate and build.
    ///
    /// # Errors
    /// Duplicate event names, unknown sources, unusable delivery modes, or
    /// invalid schemas.
    ///
    /// # Panics
    ///
    /// Panics if the operating system's random source is unavailable.
    pub fn build(self) -> Result<EventsExtension, EventsConfigError> {
        let Self {
            events,
            sources,
            list_changed,
            page_size,
            poll_lease_ttl,
            heartbeat_default,
            heartbeat_min,
            heartbeat_max,
            push_poll_interval,
            max_push_subscriptions,
            max_poll_leases,
            emit_max_events,
            emit_max_age,
            webhook,
        } = self;
        let mut epoch_bytes = [0u8; 8];
        getrandom::fill(&mut epoch_bytes).expect("the OS random source is unavailable");
        let heartbeat_default = if heartbeat_default.is_zero() {
            Duration::from_secs(30)
        } else {
            heartbeat_default
        };
        let heartbeat_min = if heartbeat_min.is_zero() {
            Duration::from_secs(1)
        } else {
            heartbeat_min
        };
        let heartbeat_max = if heartbeat_max.is_zero() {
            Duration::from_secs(120)
        } else {
            heartbeat_max
        };
        if heartbeat_min > heartbeat_max {
            return Err(EventsConfigError::InvalidHeartbeatBounds {
                min: heartbeat_min,
                max: heartbeat_max,
            });
        }
        let delivery_gate = Arc::new(tokio::sync::Mutex::new(()));
        let inner = Arc::new(Inner {
            registry: Mutex::new(Registry {
                events: BTreeMap::new(),
            }),
            listeners: Mutex::new(HashMap::new()),
            push: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            delivery_gate: Arc::clone(&delivery_gate),
            webhooks: webhook
                .map(|config| Arc::new(WebhookService::new(config, Arc::clone(&delivery_gate)))),
            epoch: u64::from_be_bytes(epoch_bytes),
            list_changed,
            page_size: if page_size == 0 { 50 } else { page_size },
            poll_lease_ttl: if poll_lease_ttl.is_zero() {
                Duration::from_secs(300)
            } else {
                poll_lease_ttl
            },
            heartbeat_default,
            heartbeat_min,
            heartbeat_max,
            push_poll_interval: if push_poll_interval.is_zero() {
                Duration::from_secs(5)
            } else {
                push_poll_interval
            },
            max_push_subscriptions: if max_push_subscriptions == 0 {
                1024
            } else {
                max_push_subscriptions
            },
            max_poll_leases: if max_poll_leases == 0 {
                4096
            } else {
                max_poll_leases
            },
            emit_max_events: if emit_max_events == 0 {
                10_000
            } else {
                emit_max_events
            },
            emit_max_age,
            reaper_started: AtomicBool::new(false),
        });
        let extension = EventsExtension { inner };
        let mut registered = HashSet::new();
        for (event, source) in events {
            if !registered.insert(event.name.clone()) {
                return Err(EventsConfigError::DuplicateEvent(event.name));
            }
            let event = extension.register(event, source)?;
            extension
                .inner
                .registry
                .lock()
                .events
                .insert(event.descriptor.name.clone(), event);
        }
        for (name, source) in sources {
            let mut registry = extension.inner.registry.lock();
            let Some(existing) = registry.events.get(&name).cloned() else {
                return Err(EventsConfigError::UnknownSource(name));
            };
            let rebuilt = extension.register(existing.descriptor.clone(), Some(source))?;
            registry.events.insert(name, rebuilt);
        }
        Ok(extension)
    }
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, McpError> {
    serde_json::to_value(value)
        .map_err(|error| McpError::internal(format!("serialize events result: {error}")))
}

fn stream_result(id: &RequestId) -> Value {
    serde_json::to_value(StreamEventsResult {
        result_type: RESULT_TYPE_COMPLETE.to_owned(),
        meta: subscription_meta(id),
    })
    .unwrap_or(Value::Null)
}

fn subscription_meta(id: &RequestId) -> Map<String, Value> {
    let mut meta_map = Map::new();
    meta_map.insert(
        meta::keys::SUBSCRIPTION_ID.to_owned(),
        subscription_id_value(id),
    );
    meta_map
}

fn subscription_id_value(id: &RequestId) -> Value {
    match id {
        RequestId::Number(n) => json!(n),
        RequestId::String(s) => json!(s),
    }
}

async fn send_notification(peer: &Peer, method: &str, params: Value) -> bool {
    peer.send(JsonRpcNotification::new(method, Some(params)).into())
        .await
        .is_ok()
}

async fn send_event(peer: &Peer, id: &RequestId, event: &EventOccurrence) -> bool {
    let mut params = serde_json::to_value(event).unwrap_or(Value::Null);
    if let Some(map) = params.as_object_mut() {
        let meta_value = map
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if !meta_value.is_object() {
            *meta_value = Value::Object(Map::new());
        }
        meta_value
            .as_object_mut()
            .expect("meta is an object")
            .insert(
                meta::keys::SUBSCRIPTION_ID.to_owned(),
                subscription_id_value(id),
            );
    }
    send_notification(peer, NOTIFICATIONS_EVENTS_EVENT, params).await
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, McpError> {
    serde_json::from_value(value)
        .map_err(|error| McpError::invalid_params(format!("invalid Events params: {error}")))
}

fn decode_page(cursor: Option<&str>, len: usize) -> Result<usize, McpError> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    let offset = cursor
        .strip_prefix("v1:")
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|offset| *offset <= len)
        .ok_or_else(|| McpError::invalid_params(format!("invalid cursor: {cursor}")))?;
    Ok(offset)
}

fn validate_arguments(event: &Arc<RegisteredEvent>, arguments: &Arguments) -> Result<(), McpError> {
    #[cfg(feature = "schema-validation")]
    {
        let value = Value::Object(arguments.clone());
        if let Err(error) = event.input_validator.validate(&value) {
            return Err(McpError::invalid_params(format!(
                "invalid arguments for `{}`: {error}",
                event.descriptor.name
            )));
        }
    }
    #[cfg(not(feature = "schema-validation"))]
    {
        let _ = (event, arguments);
    }
    Ok(())
}

fn validate_payload(
    event: &Arc<RegisteredEvent>,
    occurrence: &EventOccurrence,
) -> Result<(), McpError> {
    #[cfg(feature = "schema-validation")]
    {
        if let Err(error) = event.payload_validator.validate(&occurrence.data) {
            return Err(McpError::invalid_params(format!(
                "event payload does not match `{}` payloadSchema: {error}",
                event.descriptor.name
            )));
        }
    }
    #[cfg(not(feature = "schema-validation"))]
    {
        let _ = (event, occurrence);
    }
    Ok(())
}

/// Apply a subscription's broadcast hooks to an emit-only ring replay. The
/// caller decides how to surface per-event transformation failures; the
/// ordering and cursor assignment are shared by poll, push, and webhook.
async fn shape_ring_replay(
    source: &Arc<dyn EventSource>,
    subscription: &SubscriptionContext,
    occurrences: Vec<(u64, EventOccurrence)>,
    epoch: u64,
    name: &str,
) -> Vec<Result<EventOccurrence, McpError>> {
    let mut shaped = Vec::new();
    for (seq, occurrence) in occurrences {
        if !source.matches(subscription, &occurrence).await {
            continue;
        }
        match source.transform(subscription, &occurrence).await {
            Ok(Some(mut event)) => {
                if event.cursor.is_none() {
                    event.cursor = Some(cursor::Cursor::encode(epoch, name, seq));
                }
                shaped.push(Ok(event));
            }
            Ok(None) => {}
            Err(error) => shaped.push(Err(error)),
        }
    }
    shaped
}

#[cfg(feature = "schema-validation")]
fn compile_schema(
    name: &str,
    feature: &'static str,
    schema: &Value,
) -> Result<Arc<jsonschema::Validator>, EventsConfigError> {
    jsonschema::options()
        .build(schema)
        .map(Arc::new)
        .map_err(|error| EventsConfigError::InvalidSchema {
            name: name.to_owned(),
            feature,
            reason: error.to_string(),
        })
}

fn lease_key(subscription: &SubscriptionContext) -> String {
    // Canonical JSON is unambiguous; hashing keeps the key bounded and
    // avoids delimiter collisions between principals, names, and arguments.
    let tuple = json!([
        subscription.principal.clone(),
        subscription.name.clone(),
        Value::Object(subscription.arguments.clone())
    ]);
    let digest = <sha2::Sha256 as sha2::Digest>::digest(cursor::canonical(&tuple));
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digest[..16])
}

fn listener_key(connection: &turbomcp_core::ConnectionId, subscription: &RequestId) -> String {
    format!("{}:{subscription:?}", connection.as_str())
}

fn push_key(connection: &turbomcp_core::ConnectionId, request: &RequestId) -> String {
    format!("{}:{request:?}", connection.as_str())
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is unavailable");
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchemaChange {
    Unchanged,
    Additive,
    Breaking,
}

/// Conservative schema-evolution classifier. It recognizes the additive
/// changes the specification explicitly permits: new optional properties.
/// Anything else is treated as breaking, which terminates subscriptions
/// safely rather than silently changing their contract.
fn schema_change(old: &Value, new: &Value) -> SchemaChange {
    if old == new {
        return SchemaChange::Unchanged;
    }
    if additive(old, new) {
        SchemaChange::Additive
    } else {
        SchemaChange::Breaking
    }
}

fn additive(old: &Value, new: &Value) -> bool {
    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
        return false;
    };
    for (key, old_value) in old {
        match new.get(key) {
            Some(new_value) if new_value == old_value => {}
            Some(new_value) if key == "properties" => {
                let (Some(old_props), Some(new_props)) =
                    (old_value.as_object(), new_value.as_object())
                else {
                    return false;
                };
                for (name, old_schema) in old_props {
                    match new_props.get(name) {
                        Some(new_schema) if additive(old_schema, new_schema) => {}
                        _ => return false,
                    }
                }
            }
            _ => return false,
        }
    }
    // A schema change is additive only when every newly required property was
    // already required: making an existing optional property mandatory would
    // reject subscriptions that were valid under the old contract.
    let old_required: HashSet<&str> = old
        .get("required")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if let Some(new_required) = new.get("required").and_then(Value::as_array) {
        for required in new_required.iter().filter_map(Value::as_str) {
            if !old_required.contains(required) {
                return false;
            }
        }
    }
    true
}

/// SEP-2243 `x-mcp-header` mirror validation for Events requests.
fn check_header_mirrors(
    context: &RequestContext,
    declared: &[spi::mcp_headers::HeaderParam],
    arguments: &Arguments,
) -> Result<(), McpError> {
    let Some(observed) = context.extensions.get::<ObservedHeaders>() else {
        return Ok(());
    };
    for param in declared {
        let header = &param.header;
        let mismatch = |why: &str| {
            Err(McpError::header_mismatch(format!(
                "Mcp-Param-{header} {why}"
            )))
        };
        let body = argument_at(arguments, &param.path).filter(|value| !value.is_null());
        if let Some(value) = body {
            let unmirrorable = match value {
                Value::Array(_) | Value::Object(_) => true,
                Value::Number(number) => number
                    .as_f64()
                    .is_some_and(|f| f.fract() != 0.0 || f.abs() > 9_007_199_254_740_991.0),
                _ => false,
            };
            if unmirrorable {
                return Err(McpError::invalid_params(format!(
                    "`{}` is a header parameter (Mcp-Param-{header}), so it must be a string, a boolean, or an integer within ±(2^53−1)",
                    param.path.join(".")
                )));
            }
        }
        match (body, observed.get(header)) {
            (None, None) => {}
            (Some(_), None) => return mismatch("header is missing"),
            (None, Some(_)) => {
                return mismatch("header has no matching value in the request body");
            }
            (Some(_), Some(None)) => return mismatch("header contains invalid characters"),
            (Some(body), Some(Some(raw))) => {
                let Some(decoded) = spi::mcp_headers::decode_value(raw) else {
                    return mismatch("header has a malformed Base64 sentinel");
                };
                let matches = spi::mcp_headers::render_argument(body)
                    .is_some_and(|rendered| rendered == decoded);
                if !matches {
                    return mismatch("header does not match the request body");
                }
            }
        }
    }
    Ok(())
}

fn argument_at<'a>(arguments: &'a Arguments, path: &[String]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(arguments.get(first)?, |value, key| value.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{DeliveryMode, WebhookDelivery};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;
    use turbomcp_core::Identity;

    #[derive(Debug)]
    struct TestSource;

    #[async_trait]
    impl EventHooks for TestSource {}

    #[async_trait]
    impl EventSource for TestSource {
        async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
            Ok(PollBatch::empty(None, 1_000))
        }
    }

    #[derive(Debug)]
    struct CountingSource {
        polls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl EventHooks for CountingSource {}

    #[async_trait]
    impl EventSource for CountingSource {
        async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Ok(PollBatch::empty(None, 1_000))
        }
    }

    #[derive(Debug, Default)]
    struct LifecycleCounts {
        subscribes: AtomicUsize,
        unsubscribes: AtomicUsize,
    }

    #[derive(Debug)]
    struct LifecycleHooks {
        counts: Arc<LifecycleCounts>,
    }

    #[async_trait]
    impl EventHooks for LifecycleHooks {
        async fn on_subscribe(&self, _subscription: &SubscriptionContext) {
            self.counts.subscribes.fetch_add(1, Ordering::SeqCst);
        }

        async fn on_unsubscribe(&self, _subscription: &SubscriptionContext) {
            self.counts.unsubscribes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Debug)]
    struct ShapingHooks;

    #[async_trait]
    impl EventHooks for ShapingHooks {
        async fn matches(
            &self,
            _subscription: &SubscriptionContext,
            event: &EventOccurrence,
        ) -> bool {
            event.data.get("keep").and_then(Value::as_bool) != Some(false)
        }

        async fn transform(
            &self,
            _subscription: &SubscriptionContext,
            event: &EventOccurrence,
        ) -> Result<Option<EventOccurrence>, McpError> {
            if event.data.get("drop").and_then(Value::as_bool) == Some(true) {
                return Ok(None);
            }
            let mut event = event.clone();
            event.data["shaped"] = json!(true);
            Ok(Some(event))
        }
    }

    #[derive(Debug)]
    struct PollHookSource;

    #[async_trait]
    impl EventHooks for PollHookSource {
        async fn matches(
            &self,
            _subscription: &SubscriptionContext,
            _event: &EventOccurrence,
        ) -> bool {
            false
        }
    }

    #[async_trait]
    impl EventSource for PollHookSource {
        async fn poll(&self, _request: SourceRequest) -> Result<PollBatch, McpError> {
            Ok(PollBatch {
                events: vec![EventOccurrence::now("x", json!({"source": true}))],
                cursor: Some("source-cursor".to_owned()),
                truncated: false,
                has_more: false,
                next_poll_ms: 1_000,
            })
        }
    }

    #[derive(Debug)]
    struct DenyHooks;

    #[async_trait]
    impl EventHooks for DenyHooks {
        async fn authorize(&self, _subscription: &SubscriptionContext) -> Result<(), McpError> {
            Err(errors::forbidden("not allowed"))
        }
    }

    fn webhook_extension(source: Arc<dyn EventSource>) -> EventsExtension {
        let config = WebhookConfig::new()
            .insecure_for_tests()
            .with_poll_interval(Duration::from_secs(3600));
        EventsExtension::builder()
            .event_source(event("x"), source)
            .with_webhook(config)
            .build()
            .unwrap()
    }

    fn subscribe_params() -> SubscribeParams {
        SubscribeParams {
            name: "x".to_owned(),
            arguments: Arguments::new(),
            delivery: WebhookDelivery {
                mode: "webhook".to_owned(),
                url: "https://example.com/hook".to_owned(),
                secret: crate::signature::generate_secret(),
            },
            cursor: None,
            max_age_ms: None,
            ttl_ms: None,
        }
    }

    fn authenticated_context() -> RequestContext {
        let mut context = RequestContext::default();
        context.identity = Identity::bearer("alice", Arguments::new());
        context
    }

    fn event(name: &str) -> EventType {
        EventType::new(
            name,
            "test",
            json!({"type": "object"}),
            json!({"type": "object"}),
        )
    }

    #[test]
    fn builder_drops_webhook_when_not_configured() {
        let extension = EventsExtension::builder()
            .event(event("x"))
            .build()
            .unwrap();
        let descriptor = extension.event_types().remove(0);
        assert_eq!(
            descriptor.delivery,
            vec![DeliveryMode::Poll, DeliveryMode::Push]
        );
    }

    #[test]
    fn builder_keeps_webhook_when_configured() {
        let extension = EventsExtension::builder()
            .event(event("x"))
            .with_webhook(WebhookConfig::new().insecure_for_tests())
            .build()
            .unwrap();
        let descriptor = extension.event_types().remove(0);
        assert!(descriptor.supports(DeliveryMode::Webhook));
    }

    #[test]
    fn additive_schema_change_does_not_terminate() {
        let old = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let new = json!({"type": "object", "properties": {
            "a": {"type": "string"},
            "b": {"type": "string"}
        }});
        assert_eq!(schema_change(&old, &new), SchemaChange::Additive);
        let required = json!({"type": "object", "properties": {
            "a": {"type": "string"},
            "b": {"type": "string"}
        }, "required": ["b"]});
        assert_eq!(schema_change(&old, &required), SchemaChange::Breaking);
    }

    #[test]
    fn making_an_existing_optional_property_required_is_breaking() {
        let old = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let new = json!({"type": "object", "properties": {
            "a": {"type": "string"}
        }, "required": ["a"]});
        assert_eq!(schema_change(&old, &new), SchemaChange::Breaking);
    }

    #[test]
    fn heartbeat_bounds_reject_an_inverted_range() {
        let error = EventsExtension::builder()
            .event(event("x"))
            .with_heartbeat_bounds(
                Duration::from_secs(10),
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .build()
            .unwrap_err();
        assert_eq!(
            error,
            EventsConfigError::InvalidHeartbeatBounds {
                min: Duration::from_secs(10),
                max: Duration::from_secs(5),
            }
        );
    }

    #[tokio::test]
    async fn ring_replay_applies_subscription_hooks() {
        let source: Arc<dyn EventSource> = Arc::new(HooksOnly(ShapingHooks));
        let subscription = SubscriptionContext {
            name: "x".to_owned(),
            arguments: Arguments::new(),
            principal: None,
            subscription_id: None,
            request: RequestContext::default(),
        };
        let occurrences = vec![
            (1, EventOccurrence::now("x", json!({"keep": true}))),
            (2, EventOccurrence::now("x", json!({"keep": false}))),
            (3, EventOccurrence::now("x", json!({"drop": true}))),
        ];

        let shaped = shape_ring_replay(&source, &subscription, occurrences, 42, "x").await;

        assert_eq!(shaped.len(), 1);
        let event = shaped.into_iter().next().unwrap().unwrap();
        assert_eq!(event.data["shaped"], json!(true));
        assert!(event.cursor.is_some());
    }

    #[tokio::test]
    async fn poll_ring_replay_uses_hooks_but_source_results_stay_source_owned() {
        let source: Arc<dyn EventSource> = Arc::new(HooksOnly(ShapingHooks));
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let context = RequestContext::default();
        let bootstrap = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"keep": true})))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"keep": false})))
            .await
            .unwrap();

        let replay = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: bootstrap.cursor,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(replay.events.len(), 1);
        assert_eq!(replay.events[0].data["shaped"], json!(true));
        assert_eq!(replay.events[0].cursor, None);

        let source: Arc<dyn EventSource> = Arc::new(PollHookSource);
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let result = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].data["source"], json!(true));
        assert_eq!(result.cursor.as_deref(), Some("source-cursor"));
    }

    #[tokio::test]
    async fn emit_only_stream_replay_applies_subscription_hooks() {
        let source: Arc<dyn EventSource> = Arc::new(HooksOnly(ShapingHooks));
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let bootstrap = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &RequestContext::default(),
            )
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"keep": true})).with_event_id("keep"))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"keep": false})).with_event_id("filtered"))
            .await
            .unwrap();
        extension
            .emit(EventOccurrence::now("x", json!({"drop": true})).with_event_id("dropped"))
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let peer = Peer::new("stream-replay-test", &tx);
        let mut context = RequestContext::default();
        context.extensions.insert(peer);
        let request = JsonRpcRequest::new(
            1,
            EVENTS_STREAM,
            Some(
                serde_json::to_value(StreamParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: bootstrap.cursor,
                    max_age_ms: None,
                    heartbeat_ms: Some(60_000),
                })
                .unwrap(),
            ),
        );
        let cancel = context.cancellation.clone();
        let task = tokio::spawn({
            let extension = extension.clone();
            async move { extension.stream(request, context).await }
        });

        let mut delivered = None;
        while delivered.is_none() {
            let message = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("stream notification")
                .expect("stream open");
            let value = serde_json::to_value(message).unwrap();
            if value["method"] == json!(NOTIFICATIONS_EVENTS_EVENT) {
                delivered = Some(value["params"].clone());
            }
        }
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("stream task")
            .expect("stream join");
        assert!(result.is_ok(), "{result:?}");

        let event = delivered.unwrap();
        assert_eq!(event["eventId"], json!("keep"));
        assert_eq!(event["data"]["shaped"], json!(true));
        let mut extra_events = 0;
        while let Ok(message) = rx.try_recv() {
            let value = serde_json::to_value(message).unwrap();
            if value["method"] == json!(NOTIFICATIONS_EVENTS_EVENT) {
                extra_events += 1;
            }
        }
        assert_eq!(
            extra_events, 0,
            "filtered and dropped events must not replay"
        );
    }

    #[tokio::test]
    async fn poll_lease_subscribes_once_across_renewals() {
        let counts = Arc::new(LifecycleCounts::default());
        let source = Arc::new(HooksOnly(LifecycleHooks {
            counts: Arc::clone(&counts),
        }));
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let context = RequestContext::default();
        for _ in 0..2 {
            extension
                .poll(
                    PollParams {
                        name: "x".to_owned(),
                        arguments: Arguments::new(),
                        cursor: None,
                        max_age_ms: None,
                        max_events: None,
                    },
                    &context,
                )
                .await
                .unwrap();
        }
        assert_eq!(counts.subscribes.load(Ordering::SeqCst), 1);
        assert_eq!(counts.unsubscribes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn event_authorization_is_enforced_before_polling() {
        let source: Arc<dyn EventSource> = Arc::new(HooksOnly(DenyHooks));
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let error = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &RequestContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::FORBIDDEN
        );
    }

    #[cfg(feature = "schema-validation")]
    #[tokio::test]
    async fn event_arguments_and_payloads_are_schema_validated() {
        let mut event = event("x");
        event.input_schema = json!({
            "type": "object",
            "properties": {"channel": {"type": "string"}},
            "required": ["channel"],
            "additionalProperties": false
        });
        event.payload_schema = json!({
            "type": "object",
            "properties": {"version": {"type": "integer"}},
            "required": ["version"]
        });
        let extension = EventsExtension::builder().event(event).build().unwrap();
        let error = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: Arguments::new(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &RequestContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::INVALID_PARAMS
        );

        let registered = extension.inner.registry.lock().get("x").unwrap();
        let before = registered.ring.lock().current_cursor();
        drop(registered);
        let error = extension
            .emit(EventOccurrence::now("x", json!({"version": "one"})))
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::INVALID_PARAMS
        );
        let registered = extension.inner.registry.lock().get("x").unwrap();
        assert_eq!(registered.ring.lock().current_cursor(), before);
    }

    #[tokio::test]
    async fn event_header_mirrors_are_required_to_match_arguments() {
        let mut event = event("x");
        event.input_schema = json!({
            "type": "object",
            "properties": {
                "channel": {"type": "string", "x-mcp-header": "Channel"}
            },
            "required": ["channel"]
        });
        let extension = EventsExtension::builder().event(event).build().unwrap();
        let mut arguments = Arguments::new();
        arguments.insert("channel".to_owned(), json!("general"));
        let mut context = RequestContext::default();
        context
            .extensions
            .insert(turbomcp_core::ObservedHeaders(BTreeMap::from([(
                "Channel".to_owned(),
                Some("general".to_owned()),
            )])));
        extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments: arguments.clone(),
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap();

        context
            .extensions
            .insert(turbomcp_core::ObservedHeaders(BTreeMap::from([(
                "Channel".to_owned(),
                Some("other".to_owned()),
            )])));
        let error = extension
            .poll(
                PollParams {
                    name: "x".to_owned(),
                    arguments,
                    cursor: None,
                    max_age_ms: None,
                    max_events: None,
                },
                &context,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::HEADER_MISMATCH
        );
    }

    #[tokio::test]
    async fn emit_only_fanout_carries_the_ring_cursor() {
        let extension = EventsExtension::builder()
            .event(event("x"))
            .build()
            .unwrap();
        let registered = extension.inner.registry.lock().get("x").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let subscription = SubscriptionContext {
            name: "x".to_owned(),
            arguments: Arguments::new(),
            principal: None,
            subscription_id: None,
            request: RequestContext::default(),
        };
        extension.inner.push.lock().insert(
            "test".to_owned(),
            PushSubscriber {
                name: "x".to_owned(),
                source: Arc::clone(&registered.source),
                subscription,
                tx,
            },
        );
        drop(registered);

        extension
            .emit(EventOccurrence::now("x", json!({"value": 1})))
            .await
            .unwrap();

        match rx.try_recv().unwrap() {
            PushCommand::Event(occurrence) => assert!(occurrence.cursor.is_some()),
            other => panic!("expected an event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn emit_does_not_append_to_a_poll_backed_ring() {
        let source: Arc<dyn EventSource> = Arc::new(TestSource);
        let extension = EventsExtension::builder()
            .event_source(event("x"), source)
            .build()
            .unwrap();
        let registered = extension.inner.registry.lock().get("x").unwrap();
        let bootstrap = registered
            .ring
            .lock()
            .read(None, None, None)
            .unwrap()
            .cursor;

        extension
            .emit(EventOccurrence::now("x", json!({"value": 1})))
            .await
            .unwrap();

        let read = registered
            .ring
            .lock()
            .read(bootstrap.as_deref(), None, None)
            .unwrap();
        assert!(read.events.is_empty());
    }

    #[tokio::test]
    async fn upsert_preserves_the_source_and_replay_ring() {
        let source: Arc<dyn EventSource> = Arc::new(TestSource);
        let extension = EventsExtension::builder()
            .event_source(event("x"), Arc::clone(&source))
            .build()
            .unwrap();
        let before = extension.inner.registry.lock().get("x").unwrap();
        assert!(Arc::ptr_eq(&before.source, &source));

        extension
            .emit(EventOccurrence::now("x", json!({"value": 1})))
            .await
            .unwrap();
        let cursor = before.ring.lock().current_cursor();
        drop(before);

        let mut updated = event("x");
        updated.description = "updated".to_owned();
        extension.upsert_event(updated).await.unwrap();

        let after = extension.inner.registry.lock().get("x").unwrap();
        assert!(Arc::ptr_eq(&after.source, &source));
        let read = after.ring.lock().read(Some(&cursor), None, None).unwrap();
        assert!(!read.truncated);
    }

    #[tokio::test]
    async fn webhook_refresh_skips_the_initial_source_poll() {
        let polls = Arc::new(AtomicUsize::new(0));
        let source: Arc<dyn EventSource> = Arc::new(CountingSource {
            polls: Arc::clone(&polls),
        });
        let extension = webhook_extension(source);
        let context = authenticated_context();
        let params = subscribe_params();

        extension.subscribe(params.clone(), &context).await.unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 1);

        extension.subscribe(params, &context).await.unwrap();
        assert_eq!(polls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn webhook_subscribe_rejects_anonymous_before_polling() {
        let polls = Arc::new(AtomicUsize::new(0));
        let source: Arc<dyn EventSource> = Arc::new(CountingSource {
            polls: Arc::clone(&polls),
        });
        let extension = webhook_extension(source);
        let error = extension
            .subscribe(subscribe_params(), &RequestContext::default())
            .await
            .unwrap_err();
        assert_eq!(
            error.jsonrpc_code(&turbomcp_core::ProtocolVersion::V2026_07_28),
            turbomcp_core::codes::FORBIDDEN
        );
        assert_eq!(polls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn name_routing_is_declared_for_the_four_subscription_methods() {
        for method in [
            EVENTS_POLL,
            EVENTS_STREAM,
            EVENTS_SUBSCRIBE,
            EVENTS_UNSUBSCRIBE,
        ] {
            assert_eq!(spi::mcp_headers::name_field_for(method), Some("name"));
        }
        assert_eq!(spi::mcp_headers::name_field_for(EVENTS_LIST), None);
    }
}
